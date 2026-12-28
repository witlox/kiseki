//! `@native @posix`: the POSIX verbs over gRPC against a real server, with S3
//! as the other client of the same files.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cucumber::{given, then, when};
use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::v1 as pb;
use kiseki_proto::v1::native as np;
use kiseki_proto::v1::native::gateway_data_service_client::GatewayDataServiceClient;
use tonic::transport::Channel;
use tonic::Status;

use crate::steps::native_gateway::{cluster_ref, ctrl, ns_id, tenant_https};
use crate::KisekiWorld;

/// What a scenario has made.
#[derive(Default)]
pub struct PosixWorld {
    pub file: Option<np::Node>,
    /// The directories "src" and "dst".
    dirs: Vec<np::Node>,
    /// The names that S3 listed at one time each.
    listings: Vec<Vec<String>>,
}

/// A mount of "trials".
struct Mount {
    rpc: GatewayDataServiceClient<Channel>,
    tenant: OrgId,
    ns: NamespaceId,
}

fn root() -> np::Node {
    let kind = np::NodeKind::Root.into();
    np::Node { kind, id: vec![] }
}

#[allow(clippy::unnecessary_wraps, clippy::result_large_err)]
impl Mount {
    fn of(w: &KisekiWorld, client: &str) -> Self {
        let client = w.native.client(client);
        Self {
            rpc: client.client.rpc_client(),
            tenant: client.tenant_id,
            ns: w.native.namespaces["trials"],
        }
    }

    fn control(&self) -> Option<np::ControlFields> {
        Some(ctrl(self.tenant, None, ""))
    }

    fn ns(&self) -> Option<pb::NamespaceId> {
        Some(ns_id(self.ns))
    }

    async fn lookup(&self, parent: &np::Node, name: &str) -> Result<np::Attr, Status> {
        let req = np::PathLookupRequest {
            control: self.control(),
            namespace_id: self.ns(),
            parent: Some(parent.clone()),
            name: name.into(),
        };
        let found = self.rpc.clone().path_lookup(req).await?;
        Ok(found.into_inner().attr.expect("attributes"))
    }

    async fn create(&self, parent: &np::Node, name: &str) -> Result<np::Attr, Status> {
        let req = np::CreateRequest {
            control: self.control(),
            namespace_id: self.ns(),
            parent: Some(parent.clone()),
            name: name.into(),
            mode: np::CreateMode::Open.into(),
            verifier: vec![],
            ..np::CreateRequest::default()
        };
        let made = self.rpc.clone().create(req).await?;
        Ok(made.into_inner().attr.expect("attributes"))
    }

    async fn mkdir(&self, name: &str) -> Result<np::Attr, Status> {
        let req = np::MkdirRequest {
            control: self.control(),
            namespace_id: self.ns(),
            parent: Some(root()),
            name: name.into(),
            ..np::MkdirRequest::default()
        };
        let made = self.rpc.clone().mkdir(req).await?;
        Ok(made.into_inner().attr.expect("attributes"))
    }

    async fn write(
        &self,
        file: &np::Node,
        offset: u64,
        data: Vec<u8>,
        stable: bool,
    ) -> Result<(), Status> {
        let req = np::WriteRequest {
            control: self.control(),
            namespace_id: self.ns(),
            node: Some(file.clone()),
            offset,
            data,
            stable,
        };
        self.rpc.clone().write(req).await.map(drop)
    }

    async fn read(&self, file: &np::Node) -> Result<Vec<u8>, Status> {
        let req = np::ReadRequest {
            control: self.control(),
            namespace_id: self.ns(),
            node: Some(file.clone()),
            offset: 0,
            length: 1 << 20,
        };
        Ok(self.rpc.clone().read(req).await?.into_inner().data)
    }

    async fn fsync(&self, file: &np::Node) -> Result<(), Status> {
        let req = np::FsyncRequest {
            control: self.control(),
            namespace_id: self.ns(),
            node: Some(file.clone()),
        };
        self.rpc.clone().fsync(req).await.map(drop)
    }

    async fn unlink(&self, parent: &np::Node, name: &str) -> Result<(), Status> {
        let req = np::UnlinkRequest {
            control: self.control(),
            namespace_id: self.ns(),
            parent: Some(parent.clone()),
            name: name.into(),
        };
        self.rpc.clone().unlink(req).await.map(drop)
    }

    async fn rename(&self, from: (&np::Node, &str), to: (&np::Node, &str)) -> Result<(), Status> {
        let req = np::RenameRequest {
            control: self.control(),
            namespace_id: self.ns(),
            src_parent: Some(from.0.clone()),
            src_name: from.1.into(),
            dst_parent: Some(to.0.clone()),
            dst_name: to.1.into(),
        };
        self.rpc.clone().rename_within_shard(req).await.map(drop)
    }
}

/// `trials` as an S3 client of the tenant sees it.
struct Bucket {
    http: reqwest::Client,
    url: String,
}

impl Bucket {
    fn of(w: &KisekiWorld) -> Self {
        let tenant = w.native.client("client-a").tenant_id;
        let cluster = cluster_ref(w);
        let port = cluster.node(1).ports.s3_http;
        Self {
            http: tenant_https(cluster, tenant).expect("an S3 client"),
            url: format!("https://localhost:{port}/{}", w.native.buckets["trials"]),
        }
    }

    async fn get(&self, name: &str) -> Vec<u8> {
        let got = self.http.get(format!("{}/{name}", self.url)).send().await;
        let got = got.and_then(reqwest::Response::error_for_status);
        got.expect("GET").bytes().await.expect("the body").to_vec()
    }

    /// Which of `names` one listing has.
    async fn listed(&self, names: &[&str]) -> Vec<String> {
        let got = self.http.get(&self.url).send().await;
        let got = got.and_then(reqwest::Response::error_for_status);
        let list = got.expect("a listing").text().await.expect("the body");
        let mut keys = super::helpers::listed_keys(&list);
        keys.retain(|key| names.contains(&key.as_str()));
        keys
    }
}

fn pattern(offset: usize, len: usize) -> Vec<u8> {
    (offset..offset + len)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect()
}

#[when(regex = r#"^client-a creates the file "([^"]*)" in "trials"$"#)]
async fn when_creates(w: &mut KisekiWorld, name: String) {
    let made = Mount::of(w, "client-a").create(&root(), &name).await;
    w.native.posix.file = made.expect("create").node;
}

#[when(regex = r#"^client-a writes (\d+) KiB at offset (\d+) of "run.log"$"#)]
async fn when_writes(w: &mut KisekiWorld, kib: usize, offset: usize) {
    let (mount, file) = (
        Mount::of(w, "client-a"),
        w.native.posix.file.clone().unwrap(),
    );
    let data = pattern(offset, kib * 1024);
    let wrote = mount.write(&file, offset as u64, data, false).await;
    wrote.expect("write");
}

#[then(regex = r#"^an S3 client reads (\d+) bytes of "([^"]*)"$"#)]
async fn then_s3_reads(w: &mut KisekiWorld, len: usize, name: String) {
    let read = Bucket::of(w).get(&name).await;
    assert_eq!(read.len(), len);
    assert!(read == pattern(0, len), "other bytes");
}

#[when(regex = r#"^client-a syncs "run.log"$"#)]
async fn when_syncs(w: &mut KisekiWorld) {
    let file = w.native.posix.file.clone().unwrap();
    let synced = Mount::of(w, "client-a").fsync(&file).await;
    synced.expect("fsync");
}

#[then("client-a reads the 8 KiB back")]
async fn then_reads_back(w: &mut KisekiWorld) {
    let file = w.native.posix.file.clone().unwrap();
    let read = Mount::of(w, "client-a").read(&file).await.expect("read");
    assert!(read == pattern(0, 8192), "{} bytes", read.len());
}

#[given(r#"client-a has a file "src/file" and a directory "dst" in "trials""#)]
async fn given_files(w: &mut KisekiWorld) {
    let mount = Mount::of(w, "client-a");
    for name in ["src", "dst"] {
        let made = mount.mkdir(name).await.expect("mkdir");
        w.native.posix.dirs.push(made.node.unwrap());
    }
    let made = mount.create(&w.native.posix.dirs[0], "file").await;
    let file = made.expect("create").node.unwrap();
    let wrote = mount.write(&file, 0, pattern(0, 4096), true).await;
    wrote.expect("write");
    w.native.posix.file = Some(file);
}

#[then(r#"client-b finds, reads, changes and removes nothing in "trials""#)]
async fn then_other_tenant_finds_nothing(w: &mut KisekiWorld) {
    let file = w.native.posix.file.clone().unwrap();
    let [src, dst] = [&w.native.posix.dirs[0], &w.native.posix.dirs[1]];
    let rival = Mount::of(w, "client-b");
    // As itself, in a namespace that is not its own.
    let refused = [
        rival.lookup(src, "file").await.err(),
        rival.read(&file).await.err(),
        rival.write(&file, 0, vec![0; 9], true).await.err(),
        rival.fsync(&file).await.err(),
        rival.create(src, "other").await.err(),
        rival.rename((src, "file"), (dst, "file")).await.err(),
        rival.unlink(src, "file").await.err(),
    ];
    for refused in refused {
        let refused = refused.expect("another tenant was answered");
        assert_eq!(refused.code(), tonic::Code::NotFound, "{refused:?}");
        assert_eq!(refused.message(), "ENOENT");
    }
    // With the owner's name in the request.
    let owner = w.native.client("client-a").tenant_id;
    let liar = Mount {
        tenant: owner,
        ..rival
    };
    let refused = [
        liar.read(&file).await.err(),
        liar.unlink(src, "file").await.err(),
    ];
    for refused in refused {
        let refused = refused.expect("another tenant was answered");
        assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused:?}");
    }
}

#[then(r#"client-a still has the file "src/file""#)]
async fn then_still_there(w: &mut KisekiWorld) {
    let mount = Mount::of(w, "client-a");
    let found = mount.lookup(&w.native.posix.dirs[0], "file").await;
    let file = found.expect("lookup").node;
    assert_eq!(file, w.native.posix.file);
    let read = mount.read(&file.unwrap()).await.expect("read");
    assert!(read == pattern(0, 4096), "{} bytes", read.len());
}

#[when(
    regex = r#"^client-a renames "src/file" to "dst/file" and back (\d+) times while an S3 client lists "trials"$"#
)]
async fn when_renames_back_and_forth(w: &mut KisekiWorld, times: usize) {
    let mount = Mount::of(w, "client-a");
    let done = Arc::new(AtomicBool::new(false));
    let lists = {
        let (bucket, done) = (Bucket::of(w), Arc::clone(&done));
        tokio::spawn(async move {
            let mut lists = Vec::new();
            while !done.load(Ordering::Acquire) {
                lists.push(bucket.listed(&["src/file", "dst/file"]).await);
            }
            lists
        })
    };
    let [src, dst] = [&w.native.posix.dirs[0], &w.native.posix.dirs[1]];
    for _ in 0..times {
        for (from, to) in [(src, dst), (dst, src)] {
            let renamed = mount.rename((from, "file"), (to, "file")).await;
            renamed.expect("rename");
            let found = mount.lookup(to, "file").await.expect("the new name");
            assert_eq!(found.node, w.native.posix.file, "another node");
            let gone = mount.lookup(from, "file").await.expect_err("the old name");
            assert_eq!(gone.message(), "ENOENT");
        }
    }
    done.store(true, Ordering::Release);
    w.native.posix.listings = lists.await.expect("the listings");
}

#[then("each listing has exactly one of the two names")]
async fn then_one_name(w: &mut KisekiWorld) {
    let lists = &w.native.posix.listings;
    for list in lists {
        assert_eq!(list.len(), 1, "{list:?}");
    }
    // Both were seen, so the listings ran beside the renames.
    for name in ["src/file", "dst/file"] {
        let seen = lists.iter().any(|l| l[0] == name);
        assert!(seen, "{name} in none of {} listings", lists.len());
    }
}

#[then("the file is the same node under either name")]
async fn then_same_node(w: &mut KisekiWorld) {
    // Each lookup compared it. It has its bytes, too.
    let file = w.native.posix.file.clone().unwrap();
    let read = Mount::of(w, "client-a").read(&file).await.expect("read");
    assert!(read == pattern(0, 4096), "{} bytes", read.len());
}
