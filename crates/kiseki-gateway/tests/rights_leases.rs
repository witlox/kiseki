//! @lemma I-Acc2, I-Acc3, I-Acc5. A lease on a file is for who may write to it, and
//! tells nobody else of its holder. ADR-059 D6, D7.
//!
//! A native request says of itself only which tenant it is from, so the lists here are
//! about anyone. That a lease is its holder's, `lease_store.rs` tests.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

#[path = "common/hydrate.rs"]
#[allow(dead_code)] // The rest is for tests whose log is a spy
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use kiseki_common::ids::{CompositionId, OrgId};
use kiseki_common::rights::{Entry, Right, Rights, Source, Who};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::native::signing_keys::SigningKeys;
use kiseki_gateway::native::tcp_framed::TcpFramedPrincipal;
use kiseki_gateway::native::ServerImpl;
use kiseki_gateway::ops::{FileRef, GatewayOps as _, ReadSurface, Tells};
use kiseki_proto::native_contract::ConnectionId;
use kiseki_proto::v1::native as np;
use lists::{entry, makes, person, write, Cluster, Kept, ALL_OF_IT, NS, TENANT};
use np::acquire_lease_response::Outcome;
use tonic::{Code, Status};

const TTL_MS: u64 = 30_000;

struct There {
    _cluster: Cluster,
    gw: Arc<InMemoryGateway>,
    rights: Arc<Kept>,
    server: ServerImpl,
}

/// Alice makes things here, and anyone may do this with what she makes.
fn lets_anyone(rights: &[Right]) -> Vec<Entry> {
    let anyone = Entry {
        rights: Rights::of(rights),
        ..entry(Who::Anyone, Right::Read, ALL_OF_IT)
    };
    vec![makes("alice"), anyone]
}

fn there(rights: &[Right]) -> There {
    let cluster = Cluster::new();
    let rights = Kept::stored(lets_anyone(rights));
    let gw = Arc::new(cluster.live(&rights));
    let key = SystemMasterKey::new([0; 32], KeyEpoch(1));
    let server = ServerImpl::new(
        Arc::clone(&gw) as _,
        Arc::new(SigningKeys::new(&key, 60_000)),
    );
    There {
        _cluster: cluster,
        gw,
        rights,
        server,
    }
}

fn control(tenant: OrgId) -> np::ControlFields {
    np::ControlFields {
        tenant_id: Some(kiseki_proto::v1::OrgId {
            value: tenant.0.to_string(),
        }),
        idempotency_key: vec![1; 8],
        ..Default::default()
    }
}

fn of(tenant: OrgId) -> TcpFramedPrincipal {
    let san = format!("spiffe://kiseki/tenant/{}", tenant.0);
    TcpFramedPrincipal::new(san.as_str(), ConnectionId(1))
}

fn node(kind: np::NodeKind, id: CompositionId) -> np::Node {
    np::Node {
        kind: kind.into(),
        id: id.0.as_bytes().to_vec(),
    }
}

impl There {
    async fn file(&self, name: &str) -> np::Node {
        let id = write(&self.gw, &person("alice"), name, None).await.unwrap();
        lists::list_of(&self.gw, name, Some(id)).await;
        node(np::NodeKind::File, id)
    }

    async fn acquire_as(&self, tenant: OrgId, on: &np::Node) -> Result<Outcome, Status> {
        let req = np::AcquireLeaseRequest {
            control: Some(control(tenant)),
            namespace_id: Some(kiseki_proto::v1::NamespaceId {
                value: NS.0.to_string(),
            }),
            node: Some(on.clone()),
            mode: np::LeaseMode::Write.into(),
            requested_ttl_ms: TTL_MS,
        };
        let answer = self.server.acquire_lease(&of(tenant), req).await?;
        Ok(answer.outcome.unwrap())
    }

    async fn acquire(&self, on: &np::Node) -> Result<Outcome, Status> {
        self.acquire_as(TENANT, on).await
    }

    async fn granted(&self, on: &np::Node) -> np::LeaseGrant {
        match self.acquire(on).await.unwrap() {
            Outcome::Grant(lease) => lease,
            other => panic!("no lease: {other:?}"),
        }
    }

    async fn renew(&self, tenant: OrgId, lease: &np::LeaseGrant) -> Result<(), Status> {
        let req = np::RenewLeaseRequest {
            control: Some(control(tenant)),
            lease_id: lease.lease_id.clone(),
            ttl_ms: TTL_MS,
        };
        let answer = self.server.renew_lease(&of(tenant), req).await?;
        let renewed = matches!(
            answer.outcome,
            Some(np::renew_lease_response::Outcome::Grant(_))
        );
        assert!(renewed, "{answer:?}");
        Ok(())
    }

    async fn release(&self, tenant: OrgId, lease: &np::LeaseGrant) -> Result<(), Status> {
        let req = np::ReleaseLeaseRequest {
            control: Some(control(tenant)),
            lease_id: lease.lease_id.clone(),
        };
        let released = self.server.release_lease(&of(tenant), req).await;
        released.map(|_| ())
    }

    fn now_lets_anyone(&self, rights: &[Right]) {
        let list = lets_anyone(rights);
        self.rights.set(Some((list, Source::Stored)));
    }
}

fn code<T: std::fmt::Debug>(answer: Result<T, Status>) -> Code {
    answer.unwrap_err().code()
}

#[tokio::test]
async fn a_lease_needs_the_right_to_write() {
    let reads = there(&[Right::Pass, Right::Read]);
    let file = reads.file("f").await;
    assert_eq!(code(reads.acquire(&file).await), Code::PermissionDenied);

    // A file that nobody may know of is not there, held or not.
    let hidden = there(&[Right::Pass]);
    let file = hidden.file("f").await;
    let nothing = node(np::NodeKind::File, CompositionId(uuid::Uuid::from_u128(99)));
    let told = hidden.acquire(&file).await.unwrap_err();
    let of_nothing = hidden.acquire(&nothing).await.unwrap_err();
    assert_eq!(told.code(), Code::NotFound);
    assert_eq!(
        (told.code(), told.message()),
        (of_nothing.code(), of_nothing.message())
    );

    let writes = there(&[Right::Pass, Right::Write]);
    let file = writes.file("f").await;
    assert_eq!(writes.granted(&file).await.ttl_ms, TTL_MS);
    let held = writes.acquire(&file).await.unwrap();
    assert!(matches!(held, Outcome::Held(_)), "{held:?}");
}

#[tokio::test]
async fn a_lease_ends_with_the_right_to_write() {
    let there = there(&[Right::Pass, Right::Write]);
    let file = there.file("f").await;
    let lease = there.granted(&file).await;
    there.renew(TENANT, &lease).await.unwrap();

    // The file keeps the list it was made with, so this closes the way to it.
    there.now_lets_anyone(&[Right::Write]);
    let refused = there.renew(TENANT, &lease).await;
    assert_eq!(code(refused), Code::PermissionDenied);
    // Giving it back takes nothing from anybody.
    there.release(TENANT, &lease).await.unwrap();
    let again = there.release(TENANT, &lease).await;
    assert_eq!(code(again), Code::NotFound);
}

#[tokio::test]
async fn a_lease_is_nothing_to_another_tenant() {
    let there = there(&[Right::Pass, Right::Write]);
    let file = there.file("f").await;
    let lease = there.granted(&file).await;
    let rival = OrgId(uuid::Uuid::from_u128(8));

    assert_eq!(
        code(there.acquire_as(rival, &file).await),
        Code::NotFound,
        "the namespace is not theirs"
    );
    let none = np::LeaseGrant {
        lease_id: vec![9; 16],
        ..lease.clone()
    };
    for lease in [&lease, &none] {
        for refused in [
            there.renew(rival, lease).await,
            there.release(rival, lease).await,
        ] {
            let refused = refused.unwrap_err();
            assert_eq!(refused.code(), Code::NotFound);
            assert_eq!(refused.message(), "lease_id not found");
        }
    }
    there.renew(TENANT, &lease).await.unwrap();
}

#[tokio::test]
async fn a_lease_is_on_a_file_and_to_write() {
    let there = there(&[Right::Pass, Right::Write]);
    let root = np::Node {
        kind: np::NodeKind::Root.into(),
        id: vec![],
    };
    let a_directory = node(
        np::NodeKind::Directory,
        CompositionId(uuid::Uuid::from_u128(5)),
    );
    for on in [root, a_directory] {
        let refused = code(there.acquire(&on).await);
        assert_eq!(refused, Code::FailedPrecondition, "{on:?}");
    }

    let file = there.file("f").await;
    let req = np::AcquireLeaseRequest {
        control: Some(control(TENANT)),
        namespace_id: Some(kiseki_proto::v1::NamespaceId {
            value: NS.0.to_string(),
        }),
        node: Some(file),
        mode: np::LeaseMode::Unspecified.into(),
        requested_ttl_ms: TTL_MS,
    };
    let refused = there.server.acquire_lease(&of(TENANT), req).await;
    assert_eq!(code(refused), Code::InvalidArgument);
}

/// `I-Acc5`: GETATTR shows what is held back too, which is stored for that, but not for
/// somebody who is not shown it.
#[tokio::test]
async fn nothing_is_stored_for_who_is_not_shown_the_attributes() {
    let there = there(&[Right::Pass, Right::Write]);
    let file = there.file("f").await;
    let namespace_id = Some(kiseki_proto::v1::NamespaceId {
        value: NS.0.to_string(),
    });
    let write = np::WriteRequest {
        control: Some(control(TENANT)),
        namespace_id: namespace_id.clone(),
        node: Some(file.clone()),
        data: b"held back".to_vec(),
        ..Default::default()
    };
    there.server.write(&of(TENANT), write).await.unwrap();
    let object = || async {
        let nobody = person("alice");
        let floor = ReadSurface::PosixFloorMet;
        let which = FileRef::Name("f");
        let now = there.gw.file_now(&nobody, NS, which, floor, Tells::Nothing);
        now.await.unwrap().unwrap().object
    };
    let before = object().await;
    let getattr = np::GetattrRequest {
        control: Some(control(TENANT)),
        namespace_id,
        node: Some(file),
    };
    let told = there.server.getattr(&of(TENANT), getattr).await;
    assert_eq!(code(told), Code::NotFound);
    assert_eq!(object().await, before);
}
