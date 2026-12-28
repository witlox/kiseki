//! ADR-059 D3: the passes by which a client's own certificate says over NFS who it is. A pass
//! is given as a short-lived S3 key is, counts as long as one, and is stored nowhere.

use kiseki_common::ids::OrgId;
use kiseki_common::rights::Requester;
use kiseki_control::access_keys::pass_id;
use kiseki_control::control_audit::ControlAuditAction;
use kiseki_control::idp::session::Pass;
use kiseki_gateway::nfs_pass::{GivenPass, NoPass, Passes};
use kiseki_gateway::s3_identity::{NoKey, NotGiven};
use kiseki_gateway::tenant_key_cache::{read_pass, TenantKeyMaterial};
use kiseki_transport::nfs_pass::ShownPass;

use super::access_keys::S3Keys;
use super::sessions::{a_session, unix_seconds, MAX_TOKEN};

impl S3Keys {
    pub(super) async fn judged(
        &self,
        tenant: OrgId,
        shown: &ShownPass,
        now: impl Fn() -> u64,
    ) -> Result<(Requester, u64), NoPass> {
        let text = Some(shown.pass.as_str()).filter(|text| text.len() <= MAX_TOKEN);
        let (pass, of) = text.and_then(read_pass).ok_or(NoPass::Over)?;
        if of != tenant {
            return Err(NoPass::Over);
        }
        let open = |keys: &TenantKeyMaterial| {
            let pass: Pass = postcard::from_bytes(&keys.open_pass(&pass)?).ok()?;
            (pass.of == shown.key).then_some((pass.session, ()))
        };
        match self.that_counts(tenant, open, now).await {
            Ok((session, ())) => {
                let until = session.expires;
                Ok((Requester::identified(tenant, session.who), until))
            }
            Err(NoKey::Unavailable) => Err(NoPass::Unavailable),
            Err(_) => Err(NoPass::Over),
        }
    }

    pub(super) async fn give_pass(
        &self,
        tenant: OrgId,
        token: &str,
        (key, seconds): ([u8; 32], Option<u64>),
        now: impl Fn() -> u64,
    ) -> Result<GivenPass, NotGiven> {
        let latest = self.heard_the_latest().await;
        latest.map_err(|_| NotGiven::Unavailable)?;
        let (keys, held) = self.for_whom(tenant, token, &now).await?;
        let session = a_session(pass_id, &held, now(), seconds)?;
        let pass = Pass { of: key, session };
        let what = postcard::to_allocvec(&pass).map_err(|_| NotGiven::Unavailable)?;
        let text = keys.seal_pass(tenant, &what);
        let text = text.map_err(|_| NotGiven::Unavailable)?;
        if text.len() > MAX_TOKEN {
            return Err(NotGiven::TooLong);
        }
        let session = pass.session;
        let action = ControlAuditAction::GiveNfsPass {
            tenant,
            id: session.key,
            provider: session.who.issuer.clone(),
            signing_key: held.who.key.clone(),
        };
        self.recorded(&action).await?;
        Ok(GivenPass {
            pass: text,
            expires: session.expires,
            who: session.who,
        })
    }
}

#[tonic::async_trait]
impl Passes for S3Keys {
    async fn judge(&self, tenant: OrgId, shown: &ShownPass) -> Result<(Requester, u64), NoPass> {
        self.judged(tenant, shown, unix_seconds).await
    }

    async fn give(
        &self,
        tenant: OrgId,
        token: &str,
        key: [u8; 32],
        seconds: Option<u64>,
    ) -> Result<GivenPass, NotGiven> {
        let asked = (key, seconds);
        self.give_pass(tenant, token, asked, unix_seconds).await
    }
}
