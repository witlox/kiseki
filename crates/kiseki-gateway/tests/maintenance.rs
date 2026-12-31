//! Maintenance (`I-O6`; ADR-025, W2) in a gateway, on a real Raft log with one voter: new data is
//! refused before anything of it is stored, and what was taken before is stored and read.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

#[path = "common/hydrate.rs"]
#[allow(dead_code)]
mod hydrate;
#[path = "common/lists.rs"]
mod lists;
#[path = "common/shards.rs"]
mod shards;

use lists::{person, NS};
use shards::There;

use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::{
    CapacityTerms, ControlReadIndex, InMemoryGateway, StalenessTerms,
};
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs_ops::{FileHandle, NfsContext};
use kiseki_gateway::ops::GatewayOps as _;
use kiseki_log::maintenance::{InMaintenance, Maintenance};

/// A control plane that is asked for the tenant's room while something new is taken in. Then another
/// shard's maintenance begins, and it notes whether the node says that something is on its way.
struct Looks(Arc<Maintenance>, Mutex<Vec<bool>>);

#[async_trait::async_trait]
impl ControlReadIndex for Looks {
    async fn read_index(&self) -> Result<u64, String> {
        Ok(0)
    }
    fn applied_index(&self) -> u64 {
        0
    }
    async fn staleness_terms(&self, _: NamespaceId, _: OrgId) -> StalenessTerms {
        StalenessTerms::default()
    }
    async fn capacity_of(&self, _: OrgId) -> Result<Option<Arc<CapacityTerms>>, String> {
        self.0.set(InMaintenance {
            all: false,
            shards: [uuid::Uuid::from_u128(99)].into(),
        });
        self.1.lock().unwrap().push(self.0.is_any_on_its_way());
        self.0.set(InMaintenance::default());
        Ok(None)
    }
}

type Nfs = NfsContext<Arc<InMemoryGateway>>;

#[allow(clippy::needless_pass_by_value)]
fn asks_again<T: std::fmt::Debug>(answer: Result<T, GatewayError>) {
    let is = matches!(&answer, Err(GatewayError::ServiceUnavailable(why)) if why.contains("maintenance"));
    assert!(is, "{answer:?}");
}

async fn holds(nfs: &Nfs, file: &FileHandle, data: &[u8]) {
    assert_eq!(nfs.read(file, 0, 1 << 20).await.unwrap().data, data);
}

/// Nothing new is taken, over any protocol, and none of it is stored before it is refused. What a
/// server holds of a file is read and stored.
#[tokio::test(flavor = "multi_thread")]
async fn new_data_is_refused_before_it_is_stored() {
    let there = There::new().await;
    let mark = Arc::clone(there.log.maintenance());
    let looks = Arc::new(Looks(Arc::clone(&mark), Mutex::default()));
    there.gw.set_control_read_index(Arc::clone(&looks) as _);
    let anna = person("anna");
    let nfs = NfsContext::new(NfsGateway::new(Arc::clone(&there.gw)), anna.clone(), NS);
    let (file, _) = nfs.write_named("f", b"was".to_vec()).await.unwrap();
    nfs.write_at(&file, 0, b"new", 0).await.unwrap();
    let upload = there.gw.start_multipart(&anna, NS, "large").await.unwrap();
    there.gw.upload_part(&upload, 1, b"a part").await.unwrap();
    let seen = std::mem::take(&mut *looks.1.lock().unwrap());
    assert!(!seen.is_empty() && seen.iter().all(|on_its_way| *on_its_way));

    let all = InMaintenance {
        all: true,
        ..InMaintenance::default()
    };
    mark.set(all);
    asks_again(nfs.write_at(&file, 3, b"er", 0).await);
    asks_again(nfs.write_at(&file, 3, b"er", 2).await);
    asks_again(nfs.set_size(&file, 1).await);
    asks_again(there.gw.upload_part(&upload, 2, b"more").await);
    let put = lists::request(&anna, "object", None);
    asks_again(there.gw.write(put).await.map(|_| ()));
    let asked = looks.1.lock().unwrap().len();
    assert_eq!(asked, 0, "it is refused before anything else is asked");

    holds(&nfs, &file, b"new").await;
    nfs.commit_writes(&file).await.unwrap();
    assert!(!mark.is_any_on_its_way());

    mark.set(InMaintenance::default());
    nfs.write_at(&file, 3, b"er", 2).await.unwrap();
    holds(&nfs, &file, b"newer").await;
    there.put("object", b"it").await;
}

/// W5: of one shard. A file is in the shard of its key, whatever it is called by now.
#[tokio::test(flavor = "multi_thread")]
async fn one_shard_takes_no_new_data() {
    let there = There::new().await;
    let mark = Arc::clone(there.log.maintenance());
    let nfs = NfsGateway::new(Arc::clone(&there.gw));
    let nfs = NfsContext::new(nfs, person("anna"), NS);
    let shards = there.mapped_shards();
    let named = |shard: ShardId| {
        let there = &there;
        async move {
            for n in 0..200 {
                let name = format!("f{n}");
                if there.mapped(&name).await.0 == shard {
                    return name;
                }
            }
            panic!("no name goes there");
        }
    };
    let (here, elsewhere) = (named(shards[0]).await, named(shards[1]).await);
    let (stops, _) = nfs.write_named(&here, b"1".to_vec()).await.unwrap();
    let (goes_on, _) = nfs.write_named(&elsewhere, b"2".to_vec()).await.unwrap();
    mark.set(InMaintenance {
        all: false,
        shards: [shards[0].0].into(),
    });
    asks_again(nfs.write_at(&stops, 0, b"x", 0).await);
    asks_again(nfs.write_at(&stops, 0, b"x", 2).await);
    let put = lists::request(&person("anna"), &here, None);
    asks_again(there.gw.write(put).await.map(|_| ()));
    nfs.write_at(&goes_on, 0, b"y", 0).await.unwrap();
    holds(&nfs, &goes_on, b"y").await;
    there.put(&elsewhere, b"over").await;
}

/// W3: a client that is refused cannot go on with its upload. The upload stays, and has the whole
/// time again afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_is_not_given_up_in_maintenance() {
    let there = There::new().await;
    let anna = person("anna");
    let upload = there.gw.start_multipart(&anna, NS, "large").await.unwrap();
    there.gw.upload_part(&upload, 1, b"a part").await.unwrap();
    let mark = there.log.maintenance();
    mark.set(InMaintenance {
        all: true,
        ..InMaintenance::default()
    });
    let idle = std::time::Duration::from_millis(500);
    tokio::time::sleep(idle).await;
    there.gw.keep_open_uploads(idle).await;
    mark.set(InMaintenance::default());
    there.gw.keep_open_uploads(idle).await;
    let made = there.gw.complete_multipart(&upload, Some("large")).await;
    made.expect("it was not given up");

    let upload = there.gw.start_multipart(&anna, NS, "other").await.unwrap();
    tokio::time::sleep(idle).await;
    there.gw.keep_open_uploads(idle).await;
    let gone = there.gw.upload_part(&upload, 1, b"late").await;
    assert!(gone.is_err(), "{gone:?}");
}
