//! TLS and RPC as a client of NFS speaks them.
#![allow(dead_code)] // Each test file uses a part of it

use std::sync::Arc;

use kiseki_common::ids::OrgId;
use kiseki_gateway::nfs_xdr::XdrWriter;
use rustls::{ClientConfig, ServerConfig};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

pub const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
pub const NFS: u32 = 100_003;
pub const AUTH_SYS: u32 = 1;

/// Who signs certificates, and a server that has one.
pub struct Authority {
    pem: String,
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    pub server: Arc<ServerConfig>,
}

impl Authority {
    pub fn new() -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let pem = params.clone().self_signed(&key).unwrap().pem();
        let issuer = rcgen::Issuer::new(params, key);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = certificate(&["spiffe://cluster/fabric/1"]).signed_by(&key, &issuer);
        let server = kiseki_transport::TlsConfig::server_config_for_nfs(
            pem.as_bytes(),
            cert.unwrap().pem().as_bytes(),
            key.serialize_pem().as_bytes(),
            None,
            TENANT,
        );
        let server = Arc::new(server.unwrap());
        Self {
            pem,
            issuer,
            server,
        }
    }

    /// A client with a certificate that this authority signed.
    pub fn signed(&self, params: &rcgen::CertificateParams) -> ClientConfig {
        let key = rcgen::KeyPair::generate().unwrap();
        self.client(&params.signed_by(&key, &self.issuer).unwrap(), &key)
    }

    /// A client with one of its own.
    pub fn own(&self, params: &rcgen::CertificateParams) -> ClientConfig {
        let key = rcgen::KeyPair::generate().unwrap();
        self.client(&params.self_signed(&key).unwrap(), &key)
    }

    fn client(&self, cert: &rcgen::Certificate, key: &rcgen::KeyPair) -> ClientConfig {
        let client = kiseki_transport::TlsConfig::client_config_requiring_server_role(
            self.pem.as_bytes(),
            cert.pem().as_bytes(),
            key.serialize_pem().as_bytes(),
            kiseki_transport::roles::ROLE_FABRIC,
        );
        client.unwrap()
    }
}

/// What a certificate with these names says.
pub fn certificate(uris: &[&str]) -> rcgen::CertificateParams {
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    for uri in uris {
        let uri = rcgen::SanType::URI((*uri).try_into().unwrap());
        params.subject_alt_names.push(uri);
    }
    params
}

pub fn of_the_tenant() -> rcgen::CertificateParams {
    certificate(&[&format!("spiffe://kiseki/tenant/{}", TENANT.0)])
}

/// A call with `flavor` and no arguments but `more`.
pub fn call(flavor: u32, program: u32, version: u32, procedure: u32, more: &[u8]) -> Vec<u8> {
    let mut w = XdrWriter::new();
    for word in [9, 0, 2, program, version, procedure, flavor, 0, 0, 0] {
        w.write_u32(word);
    }
    let mut call = w.into_bytes();
    call.extend(more);
    call
}

pub async fn send(stream: &mut (impl AsyncWrite + Unpin), message: &[u8]) {
    let head = 0x8000_0000 | u32::try_from(message.len()).unwrap();
    stream.write_all(&head.to_be_bytes()).await.unwrap();
    stream.write_all(message).await.unwrap();
}

/// The next answer, without its xid. `None` if the server ended the connection.
pub async fn answer(stream: &mut (impl AsyncRead + Unpin)) -> Option<Vec<u8>> {
    let head = stream.read_u32().await.ok()?;
    let mut answer = vec![0; (head & 0x7FFF_FFFF) as usize];
    stream.read_exact(&mut answer).await.unwrap();
    assert_eq!(answer[..4], [0, 0, 0, 9]);
    Some(answer.split_off(4))
}

pub fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_be_bytes()).collect()
}

/// `REPLY`, `MSG_ACCEPTED`, a verifier that says nothing, `SUCCESS`.
pub fn done() -> Vec<u8> {
    words(&[1, 0, 0, 0, 0])
}
