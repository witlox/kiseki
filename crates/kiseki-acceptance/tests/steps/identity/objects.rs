//! Steps for the object verbs of the native API, by whoever shows a token (ADR-059 D6,
//! `I-Acc1`, `I-Acc2`, `I-Acc3`).

use std::time::{Duration, Instant};

use cucumber::{then, when};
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
                .map_err(|refused| {
                    println!("{}: {refused}", stringify!($verb));
                    Told::from(refused.code())
                })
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

    async fn makes_a_pin(self) -> Result<Vec<u8>, Told> {
        let make = np::MakeReadPinRequest {
            control: self.control(),
            namespace_id: self.bucket(),
            ttl_ms: Some(300_000),
        };
        let (made, _) = ask!(self, make_read_pin, make, &[], np::MakeReadPinResponse)?;
        Ok(made.pin_id)
    }

    async fn gets_by_pin(self, pin: &[u8], name: &str) -> Result<Vec<u8>, Told> {
        let key = Some(np::pinned_object::Key::Name(name.into()));
        let get = np::GetObjectByPinRequest {
            control: self.control(),
            namespace_id: self.bucket(),
            pin_id: pin.to_vec(),
            object: Some(np::PinnedObject { key }),
            ..Default::default()
        };
        let (got, bulk) = ask!(self, get_object_by_pin, get, &[], np::GetObjectResponse)?;
        Ok(if self.over_grpc { got.data } else { bulk })
    }

    async fn lists_by_pin(self, pin: &[u8]) -> Result<(), Told> {
        let list = np::ListObjectsByPinRequest {
            control: self.control(),
            namespace_id: self.bucket(),
            pin_id: pin.to_vec(),
            ..Default::default()
        };
        ask!(
            self,
            list_objects_by_pin,
            list,
            &[],
            np::ListObjectsResponse
        )
        .map(drop)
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

/// By each binding at each node.
fn doors<'a>(w: &'a KisekiWorld, token: Option<&'a str>) -> Vec<By<'a>> {
    let admin = false;
    let who = Client { admin, token };
    let both = |node| {
        [true, false].map(|over_grpc| By {
            w,
            node,
            over_grpc,
            who,
        })
    };
    NODES.into_iter().flat_map(both).collect()
}

/// `I-V4`: a pin has what was there, and the rights are those of now (ADR-060 D6).
#[then("over both Alice reads by a pin what she has replaced, and Bob nothing")]
async fn then_pinned(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    let [alice, bob] = ["alice", "bob"].map(|who| provider.token(who));
    let first = doors(w, Some(&alice))[0];
    assert_eq!(first.puts("pinned", b"as it was").await, Ok(()));
    let pin = first.makes_a_pin().await.expect("I-V4: a pin");
    assert_eq!(first.puts("pinned", b"as it is").await, Ok(()));
    for by in doors(w, Some(&alice)) {
        let at = format!("node {}, gRPC: {}", by.node, by.over_grpc);
        let read = by.gets_by_pin(&pin, "pinned").await;
        assert_eq!(read, Ok(b"as it was".to_vec()), "I-V4: {at}");
        let hers = by.makes_a_pin().await;
        assert!(hers.is_ok(), "{at}: {hers:?}");
        // She may not list, and a pin does not change that.
        assert_eq!(by.lists_by_pin(&pin).await, Err(Told::Refused), "{at}");
    }
    for token in [Some(bob.as_str()), None] {
        for by in doors(w, token) {
            let read = by.gets_by_pin(&pin, "pinned").await;
            assert_eq!(read, Err(Told::Refused), "I-Acc3: node {}", by.node);
        }
    }
    w.cluster.read_pin = Some(uuid::Uuid::from_slice(&pin).expect("16 bytes"));
}

#[when("the tenant's admin allows no read pins of the bucket")]
async fn when_no_pins(w: &mut KisekiWorld) {
    let tenant = w.s3_keys.keys[0].tenant.clone();
    let bucket = w.s3_keys.bucket.clone();
    let say = |step: &[&str]| {
        let args = [&["read-pins"], step].concat();
        super::super::s3_keys::admin(w, &tenant, 0, &args).expect("kiseki-admin read-pins")
    };
    let shown = || say(&["show", &bucket])["longest_ms"].clone();
    assert!(shown().is_null(), "nothing is set yet");
    say(&["longest", &bucket, "none"]);
    assert_eq!(shown(), 0);
}

#[then("within 60 seconds no node makes a pin of it, or answers by the one that is there")]
async fn then_no_pins(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    let alice = provider.token("alice");
    let pin = w.cluster.read_pin.expect("a pin");
    let until = Instant::now() + COUNTS;
    for by in doors(w, Some(&alice)) {
        loop {
            let made = by.makes_a_pin().await.map(drop);
            let read = by.gets_by_pin(pin.as_bytes(), "pinned").await.map(drop);
            if [made, read] == [Err(Told::NotSo); 2] {
                break;
            }
            let at = by.node;
            assert!(
                Instant::now() < until,
                "I-V4: node {at}: {made:?}, {read:?}"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}
