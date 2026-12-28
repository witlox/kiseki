//! `ControlService`'s calls for the identity providers of a tenant (ADR-059 D2).

use std::sync::Arc;

use kiseki_proto::v1 as pb;
use pb::change_identity_providers_request::Change as Asked;
use tonic::{Request, Response, Status};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::authz::require_tenant_admin;
use super::control_service::{control_actor, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction, ProviderChange};
use crate::idp::kerberos::{Naming, Realm, Services, SUBJECT};
use crate::idp::providers::{Change, Kept, Providers};
use crate::idp::{signing_keys, BadProvider, Provider, SigningKey};
use crate::rights::{RightsRegistry, Set};

const GROUPS_CLAIM: &str = "groups";

/// What the tenant's admin is told of one that cannot be used.
#[must_use]
pub fn told(e: &BadProvider) -> Status {
    match e {
        BadProvider::Unknown | BadProvider::NoServiceKey => Status::not_found(e.to_string()),
        BadProvider::TooMany
        | BadProvider::TooManyRemoved
        | BadProvider::TakenAway
        | BadProvider::RealmTaken
        | BadProvider::MeansOthers
        | BadProvider::NoRealm
        | BadProvider::TooManyServiceKeys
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
    let claim = Some(asked.subject_claim).filter(|claim| !claim.is_empty());
    let naming = Naming {
        claim: claim.unwrap_or_else(|| SUBJECT.to_owned()),
        realm: asked.realm.map(|realm| Realm {
            name: realm.name,
            in_subject: realm.in_subject,
            ignores_case: realm.ignores_case,
        }),
    };
    Ok(Provider {
        issuer: asked.issuer,
        audience: asked.audience,
        groups_claim: groups_claim.unwrap_or_else(|| GROUPS_CLAIM.to_owned()),
        group_prefix: asked.group_prefix,
        conditions: conditions.map(|c| (c.claim, c.value)).collect(),
        naming,
        keys: if set.is_empty() {
            Vec::new()
        } else {
            asked_keys(set)?
        },
    })
}

/// What a change is, and what of it is not used.
type Asks = (Change, ProviderChange, Vec<String>);

fn asked_change(registry: &dyn RightsRegistry, asked: Option<Asked>) -> Result<Asks, Status> {
    let missing = |what: &str| Status::invalid_argument(format!("{what} is missing"));
    let mut left_out = Vec::new();
    let (change, what) = match asked.ok_or_else(|| missing("the change"))? {
        Asked::Enter(enter) => {
            let provider = enter.provider.ok_or_else(|| missing("the provider"))?;
            let provider = asked_provider(provider, &enter.key_set)?;
            let bring_back = enter.bring_back;
            let change = Change::Enter {
                provider,
                bring_back,
                means_others: enter.means_others,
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
        Asked::Keytab(entered) => {
            let keytab = Zeroizing::new(entered.keytab);
            let (keys, others) = registry.read_keytab(&keytab)?;
            left_out = others;
            let issuer = entered.issuer;
            (
                Change::AddServiceKeys { issuer, keys },
                ProviderChange::Keytab,
            )
        }
        Asked::TakeAwayServiceKeys(which) => {
            let change = Change::TakeAwayServiceKeys {
                issuer: which.issuer,
                service: which.service,
                version: which.version,
            };
            (change, ProviderChange::TakeAwayServiceKeys)
        }
    };
    Ok((change, what, left_out))
}

/// The providers and `services` after `change`, which somebody makes who last saw them as the change
/// `seen` left them, if they say so.
///
/// # Errors
/// They are not like that any more; or `change` puts a provider in the place of one that
/// is there, and does not say what was seen: it would undo what another admin did.
pub fn make(
    set: Option<Set<Providers>>,
    mut services: Services,
    change: Change,
    seen: Option<Uuid>,
    now: u64,
) -> Result<(Providers, Services), Status> {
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
    let made = providers.make(&mut services, change, now);
    made.map_err(|e| told(&e))?;
    Ok((providers, services))
}

fn shown(
    registry: &dyn RightsRegistry,
    (all, services): (&Providers, &Services),
    kept: &Kept,
) -> pb::list_identity_providers_response::Entered {
    let provider = &kept.provider;
    let realm = provider.naming.realm.as_ref();
    let of_it = |realm: &Realm| {
        let of_it = services.values().filter(|of| of.realm == realm.name);
        let shown = of_it.map(|of| pb::KerberosService {
            name: of.name.clone(),
            keys: {
                let keys = of.keys.iter();
                let shown = keys.map(|key| pb::kerberos_service::Key {
                    version: key.version,
                    kind: registry.kind(key.kind),
                });
                shown.collect()
            },
        });
        let mut shown: Vec<_> = shown.collect();
        shown.sort_by(|a, b| a.name.cmp(&b.name));
        shown
    };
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
            subject_claim: provider.naming.claim.clone(),
            realm: realm.map(|realm| pb::KerberosRealm {
                name: realm.name.clone(),
                in_subject: realm.in_subject,
                ignores_case: realm.ignores_case,
            }),
        }),
        services: realm.map(of_it).unwrap_or_default(),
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
        let registry = self.ready_rights().await?;
        let set = registry.providers(tenant).await?;
        let services = registry.services(tenant).await?;
        let answer = set.map(|set| pb::ListIdentityProvidersResponse {
            providers: {
                let each = set.what.all().iter();
                let all = (&set.what, &services);
                each.map(|kept| shown(registry.as_ref(), all, kept))
                    .collect()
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
        let recorder = Arc::clone(self.require_audit("ChangeIdentityProviders")?);
        let registry = self.ready_rights().await?;
        let (change, what, left_out) = asked_change(registry.as_ref(), asked.change)?;
        let action = ControlAuditAction::ChangeProviders { tenant, what };
        let change = audited(recorder, actor, action, move || async move {
            registry.change_providers(tenant, change, seen).await
        });
        let change = change.await?.to_string();
        Ok(Response::new(pb::ChangeIdentityProvidersResponse {
            change,
            left_out,
        }))
    }
}

#[cfg(test)]
mod tests;
