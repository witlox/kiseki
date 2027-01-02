//! How a program of a tenant gets to a cluster: a mount, the commands of `kiseki-client`, and the
//! C and Python libraries do it in the same way.

use std::path::PathBuf;
use std::sync::Arc;

use kiseki_common::ids::OrgId;

use crate::native_remote::NativeRemoteGateway;
use crate::tls_files::TlsFiles;
use crate::token_file::TokenFile;

/// The tenant that a cluster without certificates knows.
pub const WITHOUT_CERTIFICATE: OrgId = OrgId(uuid::Uuid::from_u128(1));

/// What to connect with, and the tenant that this program is of: the certificate's, or `without`
/// one this.
///
/// # Errors
/// Only some of the files are given, or the certificate names no tenant.
pub fn tls_and_tenant(
    ca: Option<PathBuf>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    without: OrgId,
) -> Result<(Option<TlsFiles>, OrgId), String> {
    let files = TlsFiles::of(ca, cert, key)?;
    let tenant = files.as_ref().map_or(Ok(without), TlsFiles::tenant);
    Ok((files, tenant.map_err(|e| e.to_string())?))
}

/// A pool of connections to `addr`, if that server answers on them.
///
/// # Errors
/// It cannot be reached, is not a storage node, or takes neither the certificate nor the token.
pub async fn connected(
    addr: String,
    tls: Option<TlsFiles>,
    tenant: OrgId,
    pool: usize,
    tokens: Option<Arc<TokenFile>>,
) -> std::io::Result<NativeRemoteGateway> {
    let gw = match tls {
        Some(files) => NativeRemoteGateway::connect_tls(addr, files, tenant, pool, tokens).await?,
        None => NativeRemoteGateway::connect_plaintext(addr, pool).await?,
    };
    gw.accepted(tenant).await?;
    Ok(gw)
}
