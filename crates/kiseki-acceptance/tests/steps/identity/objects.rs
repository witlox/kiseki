//! Steps for the object verbs of the native API, by whoever shows a token (ADR-059 D6,
//! `I-Acc1`, `I-Acc2`, `I-Acc3`).

use std::time::{Duration, Instant};

use cucumber::then;
use kiseki_common::ids::NamespaceId;
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;

use super::super::native_gateway::{ctrl, ns_id};
use super::{framed, grpc, lookup, shown, Client, Told, COUNTS, NODES};
use crate::KisekiWorld;

/// Somebody who asks one node over one of the two bindings.
#[derive(Clone, Copy)]
pub(super) struct By<'a> {
    pub(super) w: &'a KisekiWorld,
    pub(super) node: u64,
    pub(super) over_grpc: bool,
    pub(super) who: Client<'a>,
}

/// Ask that by the client's binding: `$verb` is the RPC and the frame's name of it.
macro_rules! ask {
    ($by:expr, $verb:ident, $ask:expr, $bulk:expr, $answer:ty) => {{
        let By {
            w,
            node,
            who,
            over_grpc,
        } = $by;
        if over_grpc {
            let mut client = grpc(w, node, who).await;
            let told = client.$verb(shown(who, $ask)).await;
            told.map(|it| (it.into_inner(), Vec::new()))
                .map_err(|refused| Told::from(refused.code()))
        } else {
            let ask = postcard::to_allocvec(&$ask).expect("encoded");
            let answer = framed(w, node, who, (stringify!($verb), &ask, $bulk)).await;
            match answer.status.into() {
                Told::Served => {
                    let it: $answer = postcard::from_bytes(&answer.meta).expect("an answer");
                    Ok((it, answer.bulk))
                }
                told => Err(told),
            }
        }
    }};
}

impl By<'_> {
    fn control(self) -> Option<np::ControlFields> {
        Some(ctrl(lookup(self.w).0, None, ""))
    }

    fn bucket(self) -> Option<pb::NamespaceId> {
        let bucket = self.w.s3_keys.bucket.as_bytes();
        let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, bucket);
        Some(ns_id(NamespaceId(id)))
    }

    pub(super) async fn puts(self, name: &str, data: &[u8]) -> Result<(), Told> {
        let put = np::PutObjectRequest {
            control: self.control(),
            namespace_id: self.bucket(),
            name: name.into(),
            // A frame has the content beside the request.
            data: if self.over_grpc {
                data.to_vec()
            } else {
                Vec::new()
            },
        };
        let told: Result<(np::PutObjectResponse, _), _> =
            ask!(self, put_object, put, data, np::PutObjectResponse);
        told.map(drop)
    }

    pub(super) async fn gets(self, name: &str) -> Result<Vec<u8>, Told> {
        let get = np::GetObjectRequest {
            control: self.control(),
            namespace_id: self.bucket(),
            key: Some(np::get_object_request::Key::Name(name.into())),
            ..Default::default()
        };
        let (got, bulk) = ask!(self, get_object, get, &[], np::GetObjectResponse)?;
        Ok(if self.over_grpc { got.data } else { bulk })
    }

    async fn finds(self, name: &str) -> Result<pb::CompositionId, Told> {
        let look = np::LookupByNameRequest {
            control: self.control(),
            namespace_id: self.bucket(),
            name: name.into(),
        };
        let (found, _) = ask!(self, lookup_by_name, look, &[], np::LookupByNameResponse)?;
        Ok(found.composition_id.expect("an id"))
    }

    async fn lists(self) -> Result<(), Told> {
        let list = np::ListObjectsRequest {
            control: self.control(),
            namespace_id: self.bucket(),
            ..Default::default()
        };
        ask!(self, list_objects, list, &[], np::ListObjectsResponse).map(drop)
    }

    async fn deletes(self, id: &pb::CompositionId) -> Result<bool, Told> {
        let delete = np::DeleteObjectRequest {
            control: self.control(),
            namespace_id: self.bucket(),
            composition_id: Some(id.clone()),
        };
        let (gone, _) = ask!(self, delete_object, delete, &[], np::DeleteObjectResponse)?;
        Ok(gone.removed)
    }
}

#[then("over both Alice stores, reads and removes what is hers, and Bob nothing")]
async fn then_objects(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    let tokens = ["alice", "bob"].map(|who| provider.token(who));
    for node in NODES {
        for over_grpc in [true, false] {
            let by = |token| By {
                w,
                node,
                over_grpc,
                who: Client {
                    admin: false,
                    token,
                },
            };
            let [alice, bob] = [&tokens[0], &tokens[1]].map(|token| by(Some(token)));
            let at = format!("node {node}, gRPC: {over_grpc}");
            let name = format!("hers-{node}-{over_grpc}");
            assert_eq!(alice.puts(&name, b"hers").await, Ok(()), "I-Acc1: {at}");
            // A plain read may be some seconds old (I-CS2).
            let until = Instant::now() + COUNTS;
            let id = loop {
                match alice.finds(&name).await {
                    Ok(id) => break id,
                    Err(told) => assert!(
                        told == Told::NotThere && Instant::now() < until,
                        "{at}: {told:?}"
                    ),
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            };
            assert_eq!(alice.gets(&name).await, Ok(b"hers".to_vec()), "{at}");
            let theirs = alice.finds("k").await.expect("what the tenant stored");
            assert_eq!(alice.deletes(&theirs).await, Err(Told::Refused), "{at}");
            assert_eq!(alice.lists().await, Err(Told::Refused), "I-Acc2: {at}");

            for (what, other) in [("Bob", bob), ("nobody", by(None))] {
                let told = [
                    other.puts(&name, b"his").await,
                    other.puts("his", b"his").await,
                    other.gets(&name).await.map(drop),
                    other.finds(&name).await.map(drop),
                    other.lists().await,
                    other.deletes(&id).await.map(drop),
                ];
                assert_eq!(told, [Err(Told::Refused); 6], "I-Acc3: {what}, {at}");
            }
            assert_eq!(alice.gets(&name).await, Ok(b"hers".to_vec()), "{at}");
            assert_eq!(alice.deletes(&id).await, Ok(true), "I-Acc3: {at}");
        }
    }
}
