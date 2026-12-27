//! `ControlService`'s calls for the identity providers of a tenant (ADR-059 D2).

use std::sync::Arc;

use kiseki_proto::v1 as pb;
use pb::change_identity_providers_request::Change as Asked;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use super::authz::require_tenant_admin;
use super::control_service::{control_actor, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction, ProviderChange};
use crate::idp::providers::{Change, Kept, Providers};
use crate::idp::{signing_keys, BadProvider, Provider, SigningKey};
use crate::rights::Set;

const GROUPS_CLAIM: &str = "groups";

/// What the tenant's admin is told of one that cannot be used.
#[must_use]
pub fn told(e: &BadProvider) -> Status {
    match e {
        BadProvider::Unknown => Status::not_found(e.to_string()),
        BadProvider::TooMany
        | BadProvider::TooManyRemoved
        | BadProvider::TakenAway
        | BadProvider::TooLarge => Status::failed_precondition(e.to_string()),
        _ => Status::invalid_argument(e.to_string()),
    }
}

fn asked_keys(set: &str) -> Result<Vec<SigningKey>, Status> {
    signing_keys(set).map_err(|e| told(&e))
}

fn asked_provider(asked: pb::IdentityProvider, set: &str) -> Result<Provider, Status> {
    let groups_claim = Some(asked.groups_claim).filter(|claim| !claim.is_empty());
    let conditions = asked.required.into_iter();
    Ok(Provider {
        issuer: asked.issuer,
        audience: asked.audience,
        groups_claim: groups_claim.unwrap_or_else(|| GROUPS_CLAIM.to_owned()),
        group_prefix: asked.group_prefix,
        conditions: conditions.map(|c| (c.claim, c.value)).collect(),
        keys: if set.is_empty() {
            Vec::new()
        } else {
            asked_keys(set)?
        },
    })
}

fn asked_change(asked: Option<Asked>) -> Result<(Change, ProviderChange), Status> {
    let missing = |what: &str| Status::invalid_argument(format!("{what} is missing"));
    Ok(match asked.ok_or_else(|| missing("the change"))? {
        Asked::Enter(enter) => {
            let provider = enter.provider.ok_or_else(|| missing("the provider"))?;
            let provider = asked_provider(provider, &enter.key_set)?;
            let bring_back = enter.bring_back;
            let change = Change::Enter {
                provider,
                bring_back,
            };
            (change, ProviderChange::Enter)
        }
        Asked::Published(published) => {
            let keys = asked_keys(&published.key_set)?;
            let issuer = published.issuer;
            (Change::Fetched { issuer, keys }, ProviderChange::Keys)
        }
        Asked::TakeAwayKey(which) => {
            let (issuer, key) = (which.issuer, which.key_id);
            (
                Change::TakeAway { issuer, key },
                ProviderChange::TakeAwayKey,
            )
        }
        Asked::Remove(which) => {
            let issuer = which.issuer;
            (Change::Remove { issuer }, ProviderChange::Remove)
        }
        Asked::EndSessions(of) => {
            let issuer = Some(of.issuer).filter(|issuer| !issuer.is_empty());
            (Change::End { issuer }, ProviderChange::EndSessions)
        }
    })
}

/// The providers after `change`, which somebody makes who last saw them as the change
/// `seen` left them, if they say so.
///
/// # Errors
/// They are not like that any more; or `change` puts a provider in the place of one that
/// is there, and does not say what was seen: it would undo what another admin did.
pub fn make(
    set: Option<Set<Providers>>,
    change: Change,
    seen: Option<Uuid>,
    now: u64,
) -> Result<Providers, Status> {
    let last = set.as_ref().map(|set| set.change);
    let mut providers = set.map(|set| set.what).unwrap_or_default();
    let replaces = matches!(&change, Change::Enter { provider, .. }
        if providers.all().iter().any(|kept| kept.provider.issuer == provider.issuer));
    if seen != last && (seen.is_some() || replaces) {
        return Err(Status::failed_precondition(
            "name the change that you saw last: these providers are there already, or \
             somebody has changed them; look at them again",
        ));
    }
    providers.make(change, now).map_err(|e| told(&e))?;
    Ok(providers)
}

fn shown(all: &Providers, kept: &Kept) -> pb::list_identity_providers_response::Entered {
    let provider = &kept.provider;
    let required = provider.conditions.iter();
    let required = required.map(|(claim, value)| pb::RequiredClaim {
        claim: claim.clone(),
        value: value.clone(),
    });
    pb::list_identity_providers_response::Entered {
        provider: Some(pb::IdentityProvider {
            issuer: provider.issuer.clone(),
            audience: provider.audience.clone(),
            groups_claim: provider.groups_claim.clone(),
            group_prefix: provider.group_prefix.clone(),
            required: required.collect(),
        }),
        key_ids: provider.keys.iter().map(|key| key.id.clone()).collect(),
        removed_key_ids: all.taken_away(&provider.issuer).map(Into::into).collect(),
        ended: kept.ended,
    }
}

impl ControlGrpc {
    pub(super) async fn identity_providers(
        &self,
        request: Request<pb::ListIdentityProvidersRequest>,
    ) -> Result<Response<pb::ListIdentityProvidersResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let set = self.ready_rights().await?.providers(tenant).await?;
        let answer = set.map(|set| pb::ListIdentityProvidersResponse {
            providers: {
                let each = set.what.all().iter();
                each.map(|kept| shown(&set.what, kept)).collect()
            },
            change: set.change.to_string(),
        });
        Ok(Response::new(answer.unwrap_or_default()))
    }

    pub(super) async fn change_providers(
        &self,
        request: Request<pb::ChangeIdentityProvidersRequest>,
    ) -> Result<Response<pb::ChangeIdentityProvidersResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let asked = request.into_inner();
        let seen = super::rights::asked_replaces(&asked.replaces)?;
        let (change, what) = asked_change(asked.change)?;
        let recorder = Arc::clone(self.require_audit("ChangeIdentityProviders")?);
        let registry = self.ready_rights().await?;
        let action = ControlAuditAction::ChangeProviders { tenant, what };
        let change = audited(recorder, actor, action, move || async move {
            registry.change_providers(tenant, change, seen).await
        });
        let change = change.await?.to_string();
        Ok(Response::new(pb::ChangeIdentityProvidersResponse {
            change,
        }))
    }
}

#[cfg(test)]
mod tests;
