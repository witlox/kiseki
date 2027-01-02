//! `kiseki-admin` and the nodes it is told to ask: one where each has its own, the one that leads
//! where the cluster has one answer, and none without a certificate unless the operator says so.

use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use kiseki_proto::v1 as pb;
use tonic::codegen::{http, BoxFuture, Service};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request, Response, Status};

mod common;
use common::Ca;

const SHARD: &str = "00000000-0000-0000-0000-00000000000a";

/// What the nodes were asked, in order: which node, and the call.
type Asked = Arc<Mutex<Vec<(usize, String)>>>;

/// Stands in for a storage node. The first leads nothing and holds no shard; the others do.
#[derive(Clone)]
struct Node {
    number: usize,
    asked: Asked,
}

impl tonic::server::NamedService for Node {
    const NAME: &'static str = "kiseki.v1.StorageAdminService";
}

async fn say<Q, A>(
    request: http::Request<tonic::body::Body>,
    answer: impl Fn(Q) -> Result<A, Status>,
) -> http::Response<tonic::body::Body>
where
    Q: prost::Message + Default + 'static,
    A: prost::Message + Default + 'static,
{
    let service = tower::service_fn(|request: Request<Q>| {
        let answer = answer(request.into_inner()).map(Response::new);
        std::future::ready(answer)
    });
    let codec = tonic_prost::ProstCodec::<A, Q>::default();
    tonic::server::Grpc::new(codec)
        .unary(service, request)
        .await
}

impl Service<http::Request<tonic::body::Body>> for Node {
    type Response = http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        let Self { number, asked } = self.clone();
        let rpc = request.uri().path().rsplit('/').next().unwrap_or_default();
        let rpc = rpc.to_owned();
        asked.lock().expect("lock").push((number, rpc.clone()));
        Box::pin(async move {
            let leads = || match number {
                0 => Err(Status::failed_precondition(
                    kiseki_control::access_keys::NOT_LEADER,
                )),
                _ => Ok(()),
            };
            Ok(match rpc.as_str() {
                "ListDevices" => {
                    say(request, |_: pb::ListDevicesRequest| {
                        let device = pb::DeviceInfo {
                            device_id: format!("device-of-{number}"),
                            ..Default::default()
                        };
                        let devices = vec![device];
                        Ok(pb::ListDevicesResponse { devices })
                    })
                    .await
                }
                "DrainNode" => {
                    say(request, |_: pb::DrainNodeRequest| {
                        leads().map(|()| pb::DrainNodeResponse {})
                    })
                    .await
                }
                "SplitShard" => {
                    say(request, |ask: pb::SplitShardRequest| match number {
                        0 => Err(Status::not_found(format!(
                            "shard {} not found",
                            ask.shard_id
                        ))),
                        _ => Ok(pb::SplitShardResponse {
                            left_shard_id: ask.shard_id,
                            right_shard_id: "the-new-one".into(),
                            ..Default::default()
                        }),
                    })
                    .await
                }
                other => panic!("nobody asks for {other} here"),
            })
        })
    }
}

/// Two nodes, and what the command needs to reach them.
struct Cluster {
    dir: tempfile::TempDir,
    addrs: [String; 2],
    asked: Asked,
}

impl Cluster {
    async fn start(has_tls: bool) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let (ca, asked) = (Ca::new(), Asked::default());
        let mut addrs = [String::new(), String::new()];
        for (number, addr) in addrs.iter_mut().enumerate() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
            let listener = listener.expect("a port");
            let port = listener.local_addr().expect("an address").port();
            *addr = format!("localhost:{port}");
            let mut server = Server::builder();
            if has_tls {
                let (cert, key) = ca.sign(Some("fabric"));
                let tls = ServerTlsConfig::new()
                    .identity(Identity::from_pem(cert, key))
                    .client_ca_root(Certificate::from_pem(&ca.pem));
                server = server.tls_config(tls).expect("tls");
            }
            let asked = Arc::clone(&asked);
            let router = server
                .add_service(Node { number, asked })
                .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener));
            tokio::spawn(router);
        }
        let dir = tempfile::tempdir().expect("a directory");
        let (cert, key) = ca.sign(None);
        for (name, text) in [("ca", &ca.pem), ("cert", &cert), ("key", &key)] {
            std::fs::write(dir.path().join(name), text).expect("write");
        }
        Self { dir, addrs, asked }
    }

    fn both(&self) -> String {
        self.addrs.join(",")
    }

    /// The files of the operator's certificate.
    fn certificate(&self) -> Vec<String> {
        let all = ["ca", "cert", "key"].into_iter().flat_map(|name| {
            let file = self.dir.path().join(name).display().to_string();
            [format!("--{name}"), file]
        });
        all.collect()
    }

    /// Run it, and say what the nodes were asked meanwhile.
    async fn run(&self, words: &[&str], more: &[String]) -> (Output, Vec<(usize, String)>) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kiseki-admin"));
        command.env_clear().args(words).args(more);
        let output = tokio::task::spawn_blocking(move || command.output());
        let output = output.await.expect("join").expect("run kiseki-admin");
        (
            output,
            std::mem::take(&mut *self.asked.lock().expect("lock")),
        )
    }
}

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn err(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn calls(all: &[(usize, &str)]) -> Vec<(usize, String)> {
    all.iter().map(|(n, rpc)| (*n, (*rpc).to_owned())).collect()
}

/// A question about one node goes to the one that is named, and the answer says which it was.
#[tokio::test(flavor = "multi_thread")]
async fn the_answer_of_one_node_says_which_it_was() {
    let cluster = Cluster::start(true).await;
    let (second, tls) = (&*cluster.addrs[1], cluster.certificate());
    let words = ["device", "list", "--control", second];
    let (told, asked) = cluster.run(&words, &tls).await;
    assert!(told.status.success(), "{told:?}");
    assert_eq!(asked, calls(&[(1, "ListDevices")]));
    let text = out(&told);
    assert!(text.contains("device-of-1"), "{text}");
    assert!(
        text.ends_with(&format!("answered by x at {second}\n")),
        "{text}"
    );

    let words = ["--json", "device", "list", "--control", second];
    let (told, _) = cluster.run(&words, &tls).await;
    let told: serde_json::Value = serde_json::from_str(&out(&told)).expect("JSON");
    assert_eq!(told["devices"][0]["device_id"], "device-of-1");
    let by = serde_json::json!({ "address": second, "name": "x" });
    assert_eq!(told["answered_by"], by);

    let both = cluster.both();
    let words = ["device", "list", "--control", &both];
    let (refused, asked) = cluster.run(&words, &tls).await;
    assert_eq!(refused.status.code(), Some(2));
    assert!(err(&refused).contains("about one node"), "{refused:?}");
    assert_eq!(asked, []);
}

/// A node that does not lead, or does not hold the shard, has done nothing: the next one is asked.
#[tokio::test(flavor = "multi_thread")]
async fn the_node_that_can_do_it_is_looked_for() {
    let cluster = Cluster::start(true).await;
    let (both, tls) = (cluster.both(), cluster.certificate());
    let words = ["drain", "5", "--control", &both];
    let (told, asked) = cluster.run(&words, &tls).await;
    assert!(told.status.success(), "{told:?}");
    assert_eq!(asked, calls(&[(0, "DrainNode"), (1, "DrainNode")]));
    let words = ["shard", "split", SHARD, "--control", &both];
    let (told, asked) = cluster.run(&words, &tls).await;
    assert!(out(&told).contains("the-new-one"), "{told:?}");
    assert_eq!(asked, calls(&[(0, "SplitShard"), (1, "SplitShard")]));
    let words = ["drain", "5", "--control", &cluster.addrs[0]];
    let (refused, _) = cluster.run(&words, &tls).await;
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
}

/// Without certificates only if the operator writes it, and never beside a certificate.
#[tokio::test(flavor = "multi_thread")]
async fn no_tls_has_to_be_written_out() {
    let (plain, both) = {
        let cluster = Cluster::start(false).await;
        let both = cluster.both();
        (cluster, both)
    };
    let no_tls = ["--no-tls".to_owned()];
    let words = ["drain", "5", "--control", &both];
    let (told, asked) = plain.run(&words, &no_tls).await;
    assert!(told.status.success(), "{told:?}");
    assert_eq!(asked, calls(&[(0, "DrainNode"), (1, "DrainNode")]));

    let (refused, asked) = plain.run(&words, &[]).await;
    assert_eq!(refused.status.code(), Some(2));
    let why = err(&refused);
    assert!(why.contains("--ca") && why.contains("--no-tls"), "{why}");
    assert_eq!(asked, []);

    let more: Vec<_> = no_tls.iter().cloned().chain(plain.certificate()).collect();
    let (refused, asked) = plain.run(&words, &more).await;
    assert_eq!(refused.status.code(), Some(2));
    assert!(err(&refused).contains("not both"), "{refused:?}");
    assert_eq!(asked, []);

    let (refused, asked) = plain.run(&words, &plain.certificate()).await;
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(asked, [], "a certificate is not laid aside");
}

/// Whoever leaves the certificate away gets nothing from a node that has TLS.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_tls_takes_nobody_without_a_certificate() {
    let cluster = Cluster::start(true).await;
    for words in [
        &["drain", "5"][..],
        &["device", "list"],
        &["shard", "split", SHARD],
    ] {
        let words = [words, &["--control", &cluster.addrs[1], "--no-tls"]].concat();
        let (refused, asked) = cluster.run(&words, &[]).await;
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        assert_eq!(asked, []);
        let why = err(&refused);
        assert!(why.contains("without TLS"), "{why}");
    }
}
