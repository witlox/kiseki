//! ADR-059 D9: a bucket's policy, changed by whoever has the right to change the bucket's
//! rights, over S3. A tenant's admin does it over the control API
//! ([`super::rights::RightsAdmin`]).
//!
//! The control-plane leader judges whether they may, by the rights that the change is made
//! to. The node that serves the client says who that is, as it does for every request that
//! it serves. So this call changes a policy and nothing else: a policy only narrows
//! (`I-Acc4`), where a list could give.

use std::sync::{Arc, Weak};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::rights::{Identity, Requester};
use kiseki_composition::rights::SealedRecord;
use kiseki_control::control_audit::{audited, ControlAuditAction, ControlAuditRecorder};
use kiseki_control::policy_text;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::rights::{AskedPolicy, ChangesPolicies};
use kiseki_proto::v1 as pb;
use pb::change_policy_for_request::What;
use pb::change_policy_for_response::Outcome;
use tonic::{Code, Status};

use super::rights::{told, RightsAdmin};

/// Changes the policies of buckets for the clients of this cluster.
pub(crate) struct PolicyChanges {
    /// It knows the gateway, and the gateway knows this.
    admin: Weak<RightsAdmin>,
    audit: Arc<dyn ControlAuditRecorder>,
}

impl PolicyChanges {
    pub(crate) fn new(admin: &Arc<RightsAdmin>, audit: Arc<dyn ControlAuditRecorder>) -> Self {
        let admin = Arc::downgrade(admin);
        Self { admin, audit }
    }

    fn admin(&self) -> Result<Arc<RightsAdmin>, Status> {
        let admin = self.admin.upgrade();
        admin.ok_or_else(|| Status::unavailable("this node is stopping"))
    }

    /// What another node, `from`, asks for its client. It is on record beside whom it says
    /// that the client is: a bad node could name anybody. `None`: a call without TLS.
    ///
    /// # Errors
    /// `INVALID_ARGUMENT`: not a question, or not a policy. `UNAVAILABLE`: this node does
    /// not lead the control plane, or the change is not confirmed.
    pub(crate) async fn asked(
        &self,
        from: Option<u64>,
        ask: pb::ChangePolicyForRequest,
    ) -> Result<Outcome, Status> {
        let id = |text: &str| {
            uuid::Uuid::parse_str(text).map_err(|_| Status::invalid_argument("an id is no UUID"))
        };
        let tenant = OrgId(id(&ask.tenant_id)?);
        let namespace = NamespaceId(id(&ask.namespace_id)?);
        let text = match &ask.what {
            Some(What::Policy(text)) => Some(text.as_str()),
            Some(What::Remove(true)) => None,
            _ => return Err(Status::invalid_argument("a policy is missing")),
        };
        let who = match ask.asked_by {
            Some(by) => Requester::identified(
                tenant,
                Identity {
                    issuer: by.issuer,
                    subject: by.subject,
                    groups: by.groups,
                },
            ),
            None => Requester::unidentified(tenant),
        };
        let bucket = &ask.bucket;
        // The node that serves the client judged whether it may lock itself out.
        let policy = AskedPolicy {
            bucket,
            text,
            may_lock_out: true,
        };
        let from = from.map_or("a node without TLS".into(), |id| format!("node {id}"));
        self.here(&from, &who, namespace, policy).await
    }

    /// Do it, if this node leads the control plane. `from` is the node that serves `who`.
    async fn here(
        &self,
        from: &str,
        who: &Requester,
        namespace: NamespaceId,
        asked: AskedPolicy<'_>,
    ) -> Result<Outcome, Status> {
        let admin = self.admin()?;
        let leads = admin.registry.leads().await;
        // The leader changed since it was asked. The client asks again.
        leads.map_err(|e| Status::unavailable(e.message().to_owned()))?;
        let read = |text| policy_text::read(text, asked.bucket);
        let policy = asked.text.map(read).transpose();
        let policy = policy.map_err(Status::invalid_argument)?;
        // The audit log is for changes. Refusals are of another class (D10).
        let there = match admin.policy_for(who, namespace).await {
            Err(e) if e.code() == Code::PermissionDenied => return Ok(Outcome::NotAllowed),
            there => there?,
        };
        if policy == there {
            return Ok(Outcome::Changed);
        }
        let action = ControlAuditAction::ChangePolicy {
            tenant: who.tenant(),
            namespace,
            remove: policy.is_none(),
            by: Some(by(&admin, who).await?),
        };
        let recorder = Arc::clone(&self.audit);
        let who = who.clone();
        // One at a time for each node, apart from the buckets that gateways make.
        let actor = format!("gateway of {from}");
        let change = audited(recorder, actor, action, move || async move {
            admin.set_policy_for(&who, namespace, there, policy).await
        });
        match change.await {
            Err(e) if e.code() == Code::PermissionDenied => Ok(Outcome::NotAllowed),
            done => done.map(|()| Outcome::Changed),
        }
    }

    /// Have the leader do it.
    async fn there(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        asked: AskedPolicy<'_>,
    ) -> Result<Outcome, Status> {
        let ask = pb::ChangePolicyForRequest {
            tenant_id: who.tenant().0.to_string(),
            namespace_id: namespace.0.to_string(),
            bucket: asked.bucket.into(),
            what: Some(match asked.text {
                Some(text) => What::Policy(text.into()),
                None => What::Remove(true),
            }),
            asked_by: who.identity().map(|i| pb::AskingIdentity {
                issuer: i.issuer.clone(),
                subject: i.subject.clone(),
                groups: i.groups.clone(),
            }),
        };
        let admin = self.admin()?;
        let answer = admin.registry.change_policy_for(ask).await?;
        Ok(answer.outcome())
    }
}

/// Who it is, for the tenant's audit log: sealed under the tenant's key, as the operator
/// reads the log too (`I-Acc8`).
async fn by(admin: &RightsAdmin, who: &Requester) -> Result<String, Status> {
    let Some(identity) = who.identity() else {
        return Ok("a request without an identity".into());
    };
    let key = admin.name_key(who.tenant()).await?;
    let sealed =
        SealedRecord::of_whoever(who.tenant(), identity, uuid::Uuid::new_v4(), key.as_ref());
    let sealed = postcard::to_allocvec(&sealed.map_err(told)?);
    let sealed = sealed.map_err(|e| Status::internal(e.to_string()))?;
    Ok(STANDARD.encode(sealed))
}

/// What the gateway answers. Everything that is not certain may be in force, and may be
/// asked for again.
fn answer(outcome: Result<Outcome, Status>) -> Result<(), GatewayError> {
    let why = match outcome {
        Ok(Outcome::Changed) => return Ok(()),
        Ok(Outcome::NotAllowed) => return Err(GatewayError::AccessDenied),
        Ok(Outcome::Unspecified) => "the leader's answer is not understood".to_owned(),
        Err(e) if e.code() == Code::InvalidArgument => {
            return Err(GatewayError::InvalidArgument(e.message().into()))
        }
        Err(e) => e.message().to_owned(),
    };
    tracing::warn!(why, "a bucket's policy is not confirmed to have changed");
    let why = "the change is not confirmed, and may be in force; retry";
    Err(GatewayError::ServiceUnavailable(why.into()))
}

#[async_trait::async_trait]
impl ChangesPolicies for PolicyChanges {
    async fn change(
        &self,
        who: &Requester,
        namespace: NamespaceId,
        policy: AskedPolicy<'_>,
    ) -> Result<(), GatewayError> {
        let admin = match self.admin() {
            Ok(admin) => admin,
            Err(e) => return answer(Err(e)),
        };
        answer(if admin.registry.leads().await.is_ok() {
            let from = format!("node {}", admin.registry.node());
            self.here(&from, who, namespace, policy).await
        } else {
            self.there(who, namespace, policy).await
        })
    }
}

#[cfg(test)]
mod tests;
