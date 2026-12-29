//! @lemma I-Acc5. The native API stores nothing for who is not shown what it would tell.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use kiseki_common::rights::{Entry, Right, Rights, Who};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::native::signing_keys::SigningKeys;
use kiseki_gateway::native::tcp_framed::TcpFramedPrincipal;
use kiseki_gateway::native::ServerImpl;
use kiseki_gateway::ops::{FileRef, GatewayOps as _, ReadSurface, Tells};
use kiseki_proto::native_contract::ConnectionId;
use kiseki_proto::v1::native as np;
use lists::{entry, makes, person, write, Cluster, Kept, ALL_OF_IT, NS, TENANT};
use tonic::Code;

/// `I-Acc5`: GETATTR shows what is held back too, which is stored for that, but not for
/// somebody who is not shown it.
#[tokio::test]
async fn nothing_is_stored_for_who_is_not_shown_the_attributes() {
    // Alice makes it, and anyone may write to it.
    let anyone = Entry {
        rights: Rights::of(&[Right::Pass, Right::Write]),
        ..entry(Who::Anyone, Right::Read, ALL_OF_IT)
    };
    let cluster = Cluster::new();
    let gw = Arc::new(cluster.live(&Kept::stored(vec![makes("alice"), anyone])));
    let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let server = ServerImpl::new(
        Arc::clone(&gw) as _,
        Arc::new(SigningKeys::new(&key, 60_000)),
    );
    let id = write(&gw, &person("alice"), "f", None).await.unwrap();
    lists::list_of(&gw, "f", Some(id)).await;
    let file = np::Node {
        kind: np::NodeKind::File.into(),
        id: id.0.as_bytes().to_vec(),
    };
    let san = format!("spiffe://kiseki/tenant/{}", TENANT.0);
    let anybody = TcpFramedPrincipal::new(san.as_str(), ConnectionId(1));
    let control = np::ControlFields {
        tenant_id: Some(kiseki_proto::v1::OrgId {
            value: TENANT.0.to_string(),
        }),
        idempotency_key: vec![1; 8],
        ..Default::default()
    };
    let namespace_id = Some(kiseki_proto::v1::NamespaceId {
        value: NS.0.to_string(),
    });
    let held_back = np::WriteRequest {
        control: Some(control.clone()),
        namespace_id: namespace_id.clone(),
        node: Some(file.clone()),
        data: b"held back".to_vec(),
        ..Default::default()
    };
    server.write(&anybody, held_back).await.unwrap();
    let object = || async {
        let nobody = person("alice");
        let floor = ReadSurface::PosixFloorMet;
        let which = FileRef::Name("f");
        let now = gw.file_now(&nobody, NS, which, floor, Tells::Nothing);
        now.await.unwrap().unwrap().object
    };
    let before = object().await;
    let getattr = np::GetattrRequest {
        control: Some(control.clone()),
        namespace_id,
        node: Some(file),
    };
    let told = server.getattr(&anybody, getattr).await;
    assert_eq!(told.unwrap_err().code(), Code::NotFound);
    assert_eq!(object().await, before);
}
