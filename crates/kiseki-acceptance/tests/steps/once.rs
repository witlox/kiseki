#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `I-L16`: whatever stops while clients write, no write is in a log twice.
//! Every content is written by one request only, so its chunk names the write.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cucumber::{then, when};
use kiseki_client::remote_nfs::transport::RpcTransport;
use kiseki_gateway::nfs3_mount::{proc, MOUNT3_PROGRAM, MOUNT3_VERSION};
use kiseki_gateway::nfs_xdr::{XdrReader, XdrWriter};
use kiseki_proto::v1::log_service_client::LogServiceClient;
use kiseki_proto::v1::{OperationType, ReadDeltasRequest};

use crate::KisekiWorld;

/// RFC 1813, section 3.3.
const WRITE: u32 = 7;
const CREATE: u32 = 8;
const REMOVE: u32 = 12;
const RENAME: u32 = 14;
const COMMIT: u32 = 21;
const NFS3ERR_JUKEBOX: u32 = 10008;

/// Writers of each protocol on each node. Many, so that some writes are on
/// their way at the moment that the leader stops.
const WRITERS: usize = 8;
/// What a new leader needs, and more.
const PATIENCE: Duration = Duration::from_secs(60);

/// More than what is kept inline, and like no other.
fn content(name: &str) -> Vec<u8> {
    format!("{name};").into_bytes().repeat(1000)
}

/// What the clients were told of the write with this content.
#[derive(Clone, Debug, Default)]
pub struct Known {
    /// It has one of these names. The other ones lead nowhere.
    one_of: Vec<String>,
    not: Vec<String>,
    /// Nobody was told whether it was removed.
    may_be_gone: bool,
    /// What the log must have of it, after the write itself.
    renamed: bool,
    removed: bool,
}

struct Load {
    stop: Arc<AtomicBool>,
    told: Mutex<BTreeMap<String, Known>>,
    /// Requests that were asked again.
    again: AtomicUsize,
    /// Files whose connection was lost, and PUTs that failed.
    lost: AtomicUsize,
    failed: AtomicUsize,
}

/// One connection to an NFS server. `None`: it is not known what came of the
/// call, because the connection is gone.
struct Nfs {
    addr: SocketAddr,
    rpc: Option<(RpcTransport, Vec<u8>)>,
}

impl Nfs {
    fn call(&mut self, procedure: u32, args: XdrWriter) -> Option<(u32, Vec<u8>)> {
        let (rpc, _) = self.rpc.as_mut()?;
        let Ok(reply) = rpc.call(100_003, 3, procedure, &args.into_bytes()) else {
            self.rpc = None;
            return None;
        };
        let status = XdrReader::new(&reply).read_u32().unwrap();
        Some((status, reply))
    }

    /// The root's handle, on a connection that works.
    fn root(&mut self) -> Option<Vec<u8>> {
        if self.rpc.is_none() {
            let mut args = XdrWriter::new();
            args.write_string("/");
            let mount = RpcTransport::connect(self.addr);
            let mounted = mount.ok()?.call(
                MOUNT3_PROGRAM,
                MOUNT3_VERSION,
                proc::MNT,
                &args.into_bytes(),
            );
            let reply = mounted.ok()?;
            let mut reply = XdrReader::new(&reply);
            if reply.read_u32().ok()? != 0 {
                return None;
            }
            let root = reply.read_opaque().ok()?;
            self.rpc = Some((RpcTransport::connect(self.addr).ok()?, root));
        }
        self.rpc.as_ref().map(|(_, root)| root.clone())
    }
}

impl Load {
    /// Ask until the server says more than "later", as an NFS client does.
    fn asked(
        &self,
        nfs: &mut Nfs,
        procedure: u32,
        args: impl Fn() -> XdrWriter,
    ) -> Option<(u32, Vec<u8>)> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let (status, reply) = nfs.call(procedure, args())?;
            if status != NFS3ERR_JUKEBOX {
                return Some((status, reply));
            }
            assert!(Instant::now() < deadline, "JUKEBOX for {PATIENCE:?}");
            self.again.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Make a file, store it, give it another name, and `remove` it. `None`: the
    /// connection was lost, and what came of the last call is not known.
    fn file(&self, nfs: &mut Nfs, root: &[u8], name: &str, remove: bool) -> Option<()> {
        // Nobody else has the file, so nothing but "done" or "later" is right.
        let done = |what: &str, (status, reply): (u32, Vec<u8>)| {
            assert_eq!(status, 0, "{what} of {name}");
            reply
        };
        let made = self.asked(nfs, CREATE, || {
            let mut args = XdrWriter::new();
            args.write_opaque(root);
            args.write_string(name);
            for _ in 0..7 {
                args.write_u32(0); // UNCHECKED, and no attribute is set
            }
            args
        });
        let made = done("CREATE", made?);
        let mut made = XdrReader::new(&made);
        assert_eq!((made.read_u32().ok()?, made.read_u32().ok()?), (0, 1));
        let file = made.read_opaque().ok()?;
        let data = content(name);
        let count = u32::try_from(data.len()).unwrap();
        let written = self.asked(nfs, WRITE, || {
            let mut args = XdrWriter::new();
            args.write_opaque(&file);
            args.write_u64(0);
            args.write_u32(count);
            args.write_u32(0); // UNSTABLE: the COMMIT stores it
            args.write_opaque(&data);
            args
        });
        done("WRITE", written?);
        let stored = self.asked(nfs, COMMIT, || {
            let mut args = XdrWriter::new();
            args.write_opaque(&file);
            args.write_u64(0);
            args.write_u32(0);
            args
        });
        done("COMMIT", stored?);
        let to = format!("{name}-moved");
        let mut known = Known {
            one_of: vec![name.to_owned(), to.clone()],
            ..Known::default()
        };
        self.tell(name, &known);
        let moved = self.asked(nfs, RENAME, || {
            let mut args = XdrWriter::new();
            args.write_opaque(root);
            args.write_string(name);
            args.write_opaque(root);
            args.write_string(&to);
            args
        });
        done("RENAME", moved?);
        known.one_of = vec![to.clone()];
        known.not = vec![name.to_owned()];
        known.renamed = true;
        known.may_be_gone = remove;
        self.tell(name, &known);
        if remove {
            let removed = self.asked(nfs, REMOVE, || {
                let mut args = XdrWriter::new();
                args.write_opaque(root);
                args.write_string(&to);
                args
            });
            done("REMOVE", removed?);
            known.not.append(&mut known.one_of);
            known.removed = true;
            self.tell(name, &known);
        }
        Some(())
    }

    fn tell(&self, content: &str, known: &Known) {
        let mut told = self.told.lock().unwrap();
        told.insert(content.to_owned(), known.clone());
    }

    fn write_files(&self, addr: SocketAddr, who: &str) {
        let mut nfs = Nfs { addr, rpc: None };
        for n in 0.. {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            let Some(root) = nfs.root() else {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            let name = format!("{who}-{n}");
            if self.file(&mut nfs, &root, &name, n % 3 == 0).is_none() {
                self.lost.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// A PUT that is not answered with success is not sent again: a client that
    /// repeats it makes another write (ADR-042 §8).
    async fn put_objects(&self, http: reqwest::Client, bucket: String, who: String) {
        for n in 0.. {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            let name = format!("{who}-{n}");
            let put = http.put(format!("{bucket}/{name}")).body(content(&name));
            match put.send().await {
                Ok(done) if done.status().is_success() => {
                    let one_of = vec![name.clone()];
                    let known = Known {
                        one_of,
                        ..Known::default()
                    };
                    self.tell(&name, &known);
                }
                _ => {
                    self.failed.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    /// Let 100 more writes be acknowledged.
    async fn more(&self) {
        let enough = self.told.lock().unwrap().len() + 100;
        let deadline = Instant::now() + PATIENCE;
        while self.told.lock().unwrap().len() < enough {
            assert!(Instant::now() < deadline, "too few writes");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[when(
    regex = r"^clients write files and objects on every node while the leader is killed and restarted (\d+) times$"
)]
async fn when_leaders_stop_under_load(w: &mut KisekiWorld, times: usize) {
    let load = Arc::new(Load {
        stop: Arc::default(),
        told: Mutex::default(),
        again: AtomicUsize::default(),
        lost: AtomicUsize::default(),
        failed: AtomicUsize::default(),
    });
    let guard = w.cluster.cluster_guard.as_mut().expect("a cluster");
    let (mut files, mut objects) = (Vec::new(), Vec::new());
    for node in guard.nodes() {
        let nfs = SocketAddr::from((Ipv4Addr::LOCALHOST, node.ports.nfs_tcp));
        for writer in 0..WRITERS {
            let (id, here) = (node.node_id, Arc::clone(&load));
            let who = format!("once-f{id}-{writer}");
            files.push(tokio::task::spawn_blocking(move || {
                here.write_files(nfs, &who);
            }));
            let (http, here) = (node.http.clone(), Arc::clone(&load));
            let (bucket, who) = (
                format!("{}/default", node.s3_base),
                format!("once-o{id}-{writer}"),
            );
            objects.push(tokio::spawn(async move {
                here.put_objects(http, bucket, who).await;
            }));
        }
    }
    for _ in 0..times {
        load.more().await;
        let leader = guard.leader_id().await.expect("a leader");
        guard.kill_node(leader).await.unwrap();
        load.more().await;
        guard.restart_node(leader).await.unwrap();
    }
    load.more().await;
    load.stop.store(true, Ordering::Release);
    for writer in files.into_iter().chain(objects) {
        writer.await.expect("a client failed");
    }
    let told = std::mem::take(&mut *load.told.lock().unwrap());
    let count = |n: &AtomicUsize| n.load(Ordering::Relaxed);
    let (again, lost) = (count(&load.again), count(&load.lost));
    eprintln!(
        "under load: {} writes told, {again} requests asked again, {lost} files lost sight of, {} PUTs failed",
        told.len(),
        count(&load.failed)
    );
    assert!(again > 0, "no request was asked again");
    // Only the clients of a node that stops lose their connections.
    assert!(lost <= WRITERS * times, "{lost} connections lost");
    w.cluster.once_told = told;
}

/// Which write an entry of the log is, if it says so in clear: the one of its
/// chunk, or the rename or the removal of its object.
fn writes_of(delta: &kiseki_proto::v1::Delta) -> Vec<(i32, Vec<u8>)> {
    let header = delta.header.as_ref().unwrap();
    match header.operation() {
        OperationType::Create | OperationType::Update => {
            let chunks: BTreeSet<_> = (header.chunk_refs.iter())
                .map(|c| c.chunk_id.as_ref().unwrap().value.clone())
                .collect();
            chunks.into_iter().map(|c| (1, c)).collect()
        }
        OperationType::Rename => vec![(2, header.hashed_key.clone())],
        OperationType::Delete => vec![(3, header.hashed_key.clone())],
        _ => Vec::new(),
    }
}

#[then("no write is in a node's log twice")]
async fn then_no_write_twice(w: &mut KisekiWorld) {
    let guard = w.cluster.cluster_guard.as_ref().expect("a cluster");
    let told = &w.cluster.once_told;
    let least = [
        told.len(),
        told.values().filter(|known| known.renamed).count(),
        told.values().filter(|known| known.removed).count(),
    ];
    let deadline = Instant::now() + PATIENCE;
    for node in guard.nodes() {
        let url = format!("http://127.0.0.1:{}", node.ports.grpc_data);
        let mut log = LogServiceClient::connect(url).await.unwrap();
        let (mut from, mut seen) = (1, BTreeMap::<(i32, Vec<u8>), Vec<u64>>::new());
        loop {
            let read = log.read_deltas(ReadDeltasRequest {
                shard_id: Some(kiseki_proto::v1::ShardId {
                    value: uuid::Uuid::from_u128(1).to_string(),
                }),
                from,
                to: u64::MAX,
            });
            let deltas = read.await.unwrap().into_inner().deltas;
            let Some(last) = deltas.last() else {
                // A follower can be some entries behind.
                let of = |kind: i32| seen.keys().filter(|write| write.0 == kind).count();
                let all = (1..).zip(least).all(|(kind, least)| of(kind) >= least);
                if all || Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            from = last.header.as_ref().unwrap().sequence + 1;
            for delta in &deltas {
                let at = delta.header.as_ref().unwrap().sequence;
                for write in writes_of(delta) {
                    seen.entry(write).or_default().push(at);
                }
            }
        }
        let twice: Vec<_> = seen.values().filter(|at| at.len() > 1).collect();
        assert!(
            twice.is_empty(),
            "node-{}: twice at {twice:?}",
            node.node_id
        );
        for (kind, least) in (1..).zip(least) {
            let seen = seen.keys().filter(|write| write.0 == kind).count();
            assert!(least > 0 && seen >= least, "{kind}: {seen} of {least}");
        }
    }
}

#[then("every node has what the clients were told of")]
async fn then_every_node_has_it(w: &mut KisekiWorld) {
    let told = &w.cluster.once_told;
    let guard = w.cluster.cluster_guard.as_ref().expect("a cluster");
    let deadline = Instant::now() + PATIENCE;
    for node in guard.nodes() {
        // What has the name, once the node says so or that nothing has it.
        let read = async |name: &str| {
            let url = format!("{}/default/{name}", node.s3_base);
            loop {
                let read = node.http.get(&url).send().await.unwrap();
                let status = read.status();
                if status.is_success() {
                    return Some(read.bytes().await.unwrap());
                }
                if status == reqwest::StatusCode::NOT_FOUND {
                    return None;
                }
                let late = Instant::now() >= deadline;
                assert!(!late, "{name} on node-{}: {status}", node.node_id);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        for (what, known) in told {
            let mut found = 0;
            for name in &known.one_of {
                if let Some(body) = read(name).await {
                    assert_eq!(body, content(what), "{name} on node-{}", node.node_id);
                    found += 1;
                }
            }
            let wanted = usize::from(!known.one_of.is_empty());
            assert!(
                found == wanted || (found == 0 && known.may_be_gone),
                "{what} on node-{}: found under {found} of {:?}",
                node.node_id,
                known.one_of
            );
            for name in &known.not {
                let there = read(name).await.is_some();
                assert!(!there, "{name} is still on node-{}", node.node_id);
            }
        }
    }
}
