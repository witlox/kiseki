//! ADR-059 D3, for NFS: the pass by which a client's certificate says who it is.

use std::sync::Arc;

use kiseki_common::ids::OrgId;
use kiseki_common::rights::{Identity, Requester};
use kiseki_transport::nfs_pass::ShownPass;

use crate::mem_gateway::rights::NotGiven;
use crate::nfs_gss::Gss;

/// Why a pass does not count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoPass {
    /// Not any more, or it never did.
    Over,
    /// This node can't tell now.
    Unavailable,
}

/// A pass for one public key.
pub struct GivenPass {
    /// What goes into the certificate, behind [`NFS_PASS`](kiseki_transport::nfs_pass::NFS_PASS).
    pub pass: String,
    /// It holds before this second (Unix time).
    pub expires: u64,
    /// Whom the provider vouched for.
    pub who: Identity,
}

/// Where passes are given out and judged.
#[async_trait::async_trait]
pub trait Passes: Send + Sync {
    /// Who shows `shown` to a listener of `tenant`, by what holds now, and the second at which
    /// that is over (Unix time). A pass of another tenant is refused before anything is asked
    /// about that tenant.
    ///
    /// # Errors
    /// See [`NoPass`].
    async fn judge(&self, tenant: OrgId, shown: &ShownPass) -> Result<(Requester, u64), NoPass>;

    /// A pass for whom `token` names, of a provider of `tenant`, and for the public key with
    /// the SHA-256 `key`. It holds for `seconds`, if they ask for a time.
    ///
    /// # Errors
    /// See [`NotGiven`].
    async fn give(
        &self,
        tenant: OrgId,
        token: &str,
        key: [u8; 32],
        seconds: Option<u64>,
    ) -> Result<GivenPass, NotGiven>;
}

/// For a node that keeps no identity providers.
pub struct NoPasses;

#[async_trait::async_trait]
impl Passes for NoPasses {
    async fn judge(&self, _: OrgId, _: &ShownPass) -> Result<(Requester, u64), NoPass> {
        Err(NoPass::Over)
    }

    async fn give(
        &self,
        _: OrgId,
        _: &str,
        _: [u8; 32],
        _: Option<u64>,
    ) -> Result<GivenPass, NotGiven> {
        Err(NotGiven::Refused)
    }
}

/// What a listener of NFS with TLS needs.
#[derive(Clone)]
pub struct NfsTls {
    /// It takes certificates with a pass, and those of the listener's tenant.
    pub config: Arc<rustls::ServerConfig>,
    /// Judges the passes.
    pub passes: Arc<dyn Passes>,
    /// Takes Kerberos tickets. All listeners of a tenant have the same one.
    pub gss: Option<Arc<Gss>>,
}
