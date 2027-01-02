//! `I-NG7` on a real cluster: what is done with a tenant's data is on record once, or the audit
//! log says of which node and time records are missing (ADR-009 §2).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

use tokio::task::JoinHandle;

use super::nfs::{certificate_from, over_v3, refused, Asks};
use super::objects::By;
use super::*;
use crate::steps::client_mount::OWNER;
use crate::steps::native_gateway::tenant_https;
use crate::steps::s3_keys::{admin_ends, S3Keys, OPEN};

/// A request that a client has sent. Its size tells it from every other of the scenario.
#[derive(Clone, Debug)]
pub(super) struct Asked {
    pub(super) node: u64,
    /// Protocol, operation and who asked. Nobody shows who they are in a load.
    pub(super) what: (&'static str, &'static str, Option<&'static str>),
    bytes: u64,
    /// What the record has to say, `None` if the client had no answer.
    outcome: Option<&'static str>,
    /// When it was sent, and when it was answered or given up.
    pub(super) ms: [u64; 2],
}

/// What clients asked for, and what happened to the nodes meanwhile.
#[derive(Default)]
pub(super) struct Clients {
    pub(super) asked: Vec<Asked>,
    /// The node that was killed, and when.
    killed: Option<(u64, u64)>,
}

pub(super) fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    u64::try_from(now.expect("after 1970").as_millis()).expect("fits")
}

/// No two requests of a scenario have the same size.
fn next_size() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1_000);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn content(size: u64) -> String {
    "r".repeat(usize::try_from(size).expect("fits"))
}

/// `2026-12-28T17:30:58.112Z` in milliseconds since 1970.
fn ms_of(text: &str) -> u64 {
    let numbers = text.split(|c: char| !c.is_ascii_digit());
    let numbers = numbers.filter(|n| !n.is_empty());
    let numbers: Vec<u64> = numbers.map(|n| n.parse().expect("a number")).collect();
    let [year, month, day, h, m, s, ms] = numbers[..] else {
        panic!("{text} is no time");
    };
    // Years begin in March.
    let (y, of) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * of + 2) / 5 + day - 1 - 719_468;
    (((days * 24 + h) * 60 + m) * 60 + s) * 1_000 + ms
}

/// What `kiseki-admin operation-records read` tells the admin of a tenant.
#[derive(Debug, Default)]
pub(in crate::steps) struct Trail {
    pub(in crate::steps) records: Vec<serde_json::Value>,
    /// Up to when each node's records are there.
    complete: std::collections::BTreeMap<u64, u64>,
    /// The node, and from when to when.
    pub(super) gaps: Vec<(u64, [u64; 2])>,
    /// Up to when a node's records were removed.
    pub(super) removed: std::collections::BTreeMap<u64, u64>,
    /// For a receiver: the tenant's own events, with their numbers.
    pub(in crate::steps) events: Vec<(u64, String)>,
}

pub(in crate::steps) fn trail(w: &KisekiWorld, tenant: uuid::Uuid) -> Result<Trail, String> {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let admin = certs.mint_tenant_admin_cert(&tenant.to_string());
    let read = ["operation-records", "read", "2026-01-01"];
    let (told, ended) = admin_ends(w, &admin, 0, &read);
    match ended {
        // Every line is there, and one of them says what is missing.
        Err(why) if !why.contains("this is not all") => return Err(why),
        _ => {}
    }
    Ok(told_by(&told))
}

/// What these lines of `--json` say.
pub(in crate::steps) fn told_by(lines: &str) -> Trail {
    let mut trail = Trail::default();
    for line in lines.lines() {
        let line: serde_json::Value = serde_json::from_str(line).expect("JSON");
        if let Some(number) = line["event"].as_u64() {
            let text = line["text"].as_str().expect("a text").to_owned();
            trail.events.push((number, text));
            continue;
        }
        if !line["events_after"].is_null() {
            continue;
        }
        let at = |value: &serde_json::Value| ms_of(value.as_str().expect("a time"));
        let node = line["node"].as_u64().expect("a node");
        if let Some(gaps) = line["gaps"].as_array() {
            trail.complete.insert(node, at(&line["complete_to"]));
            if !line["removed_before"].is_null() {
                trail.removed.insert(node, at(&line["removed_before"]));
            }
            let gaps = gaps
                .iter()
                .map(|gap| (node, [at(&gap["from"]), at(&gap["to"])]));
            trail.gaps.extend(gaps);
        } else {
            trail.records.push(line);
        }
    }
    trail
}

/// The audit log once it has every node's records up to now.
pub(super) async fn complete_trail(w: &KisekiWorld, within: Duration) -> Trail {
    let (now, until) = (now_ms(), Instant::now() + within);
    loop {
        let trail = trail(w, OWNER);
        let is_there = |trail: &Trail| {
            let to = |node| trail.complete.get(node).copied().unwrap_or(0);
            NODES.iter().all(|node| to(node) >= now)
        };
        match trail {
            Ok(trail) if is_there(&trail) => return trail,
            told => {
                let told = told.map(|trail| (trail.complete, trail.gaps));
                assert!(Instant::now() < until, "not complete to {now}: {told:?}");
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

impl Asked {
    pub(super) fn was_served(&self) -> bool {
        self.outcome == Some("done")
    }

    /// The records of it.
    pub(super) fn records<'a>(&self, trail: &'a Trail) -> Vec<&'a serde_json::Value> {
        let (_, operation, _) = self.what;
        let of_it = |record: &&serde_json::Value| {
            record["bytes"] == self.bytes && record["operation"] == operation
        };
        trail.records.iter().filter(of_it).collect()
    }

    pub(super) fn may_be_missing(&self, trail: &Trail) -> bool {
        let [sent, over] = self.ms;
        let hit = |(node, [from, to]): &(u64, [u64; 2])| {
            *node == self.node && *from <= over && sent <= *to
        };
        trail.gaps.iter().any(hit)
    }

    /// Why the audit log does not say what was done.
    fn wrong(&self, trail: &Trail) -> Option<String> {
        let records = self.records(trail);
        let (surface, _, who) = self.what;
        let right = |record: &serde_json::Value| {
            record["node"] == self.node
                && record["surface"] == surface
                && record["identity"]["subject"].as_str() == who
                && self
                    .outcome
                    .is_none_or(|wanted| record["outcome"] == wanted)
        };
        let fine = match records[..] {
            [one] => right(one),
            [] => self.outcome.is_none() || self.may_be_missing(trail),
            _ => false,
        };
        (!fine).then(|| format!("{self:?}: {records:?}"))
    }
}

pub(super) fn all_on_record(asked: &[Asked], trail: &Trail) {
    let wrong: Vec<_> = asked
        .iter()
        .filter_map(|asked| asked.wrong(trail))
        .collect();
    let some = &wrong[..wrong.len().min(5)];
    let gaps = &trail.gaps;
    let (count, of) = (wrong.len(), asked.len());
    assert!(
        wrong.is_empty(),
        "I-NG7: {count} of {of}: {some:#?}, gaps {gaps:?}"
    );
}

/// Until every node goes by the switch.
#[when("the tenant's admin has reads recorded")]
async fn when_reads_are_recorded(w: &mut KisekiWorld) {
    let tenant = w.s3_keys.keys[0].tenant.clone();
    let turned = admin(w, &tenant, 1, &["operation-records", "reads", "on"]);
    turned.expect("turned on");
    let https = tenant_https(cluster(w), OrgId(OWNER)).expect("a client");
    let until = Instant::now() + COUNTS;
    loop {
        for node in NODES {
            let port = cluster(w).node(node).ports.s3_http;
            let get = https.get(format!("https://localhost:{port}/default/nothing"));
            get.send().await.expect("an answer");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let trail = trail(w, OWNER);
        let reads_at = |trail: &Trail, node: u64| {
            let mut records = trail.records.iter();
            records.any(|record| record["node"] == node && record["operation"] == "read")
        };
        match trail {
            Ok(trail) if NODES.iter().all(|node| reads_at(&trail, *node)) => return,
            told => assert!(Instant::now() < until, "no reads: {told:?}"),
        }
    }
}

/// What Alice and Bob do at one node, over every protocol.
struct AtNode<'a> {
    w: &'a KisekiWorld,
    node: u64,
    asked: Vec<Asked>,
}

impl AtNode<'_> {
    fn note(
        &mut self,
        what: (&'static str, &'static str, &'static str),
        bytes: u64,
        outcome: &'static str,
        sent: u64,
    ) {
        let (surface, operation, who) = what;
        self.asked.push(Asked {
            node: self.node,
            what: (surface, operation, Some(who)),
            bytes,
            outcome: Some(outcome),
            ms: [sent, now_ms()],
        });
    }

    async fn over_s3(&mut self, [alice, bob]: [&str; 2]) {
        let (w, node) = (self.w, self.node);
        let hers = exchanged(w, node, alice).await.expect("vouched for");
        let his = exchanged(w, node, bob).await.expect("vouched for");
        let path = format!("/default/s3-{node}");
        let [mine, theirs] = [next_size(), next_size()];
        let sent = now_ms();
        let told = hers.told(w, node, ("PUT", &path, Some(&content(mine))));
        assert_eq!(told.0, 200, "{told:?}");
        self.note(("s3", "write", "alice"), mine, "done", sent);
        let told = his.told(w, node, ("PUT", &path, Some(&content(theirs))));
        assert_eq!(told.0, 403, "{told:?}");
        self.note(("s3", "write", "bob"), theirs, "not-permitted", sent);
        // A plain read may be some seconds old (I-CS2).
        let until = Instant::now() + COUNTS;
        while hers.told(w, node, ("GET", &path, None)).0 != 200 {
            assert!(Instant::now() < until, "node {node} does not serve {path}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.note(("s3", "read", "alice"), mine, "done", sent);
    }

    async fn over_native(&mut self, tokens: [&str; 2]) {
        let (w, node) = (self.w, self.node);
        for over_grpc in [true, false] {
            let [alice, bob] = tokens.map(|token| By {
                w,
                node,
                over_grpc,
                who: Client {
                    admin: false,
                    token: Some(token),
                },
            });
            let name = format!("native-{node}-{over_grpc}");
            let [mine, theirs] = [next_size(), next_size()];
            let sent = now_ms();
            let told = alice.puts(&name, content(mine).as_bytes()).await;
            assert_eq!(told, Ok(()), "gRPC {over_grpc}");
            self.note(("native", "write", "alice"), mine, "done", sent);
            let told = bob.puts(&name, content(theirs).as_bytes()).await;
            assert!(told.is_err(), "gRPC {over_grpc}");
            self.note(("native", "write", "bob"), theirs, "not-permitted", sent);
            let until = Instant::now() + COUNTS;
            while let Err(told) = alice.gets(&name).await {
                assert!(Instant::now() < until, "gRPC {over_grpc}: {told:?}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            self.note(("native", "read", "alice"), mine, "done", sent);
        }
    }

    async fn over_nfs(&mut self, [hers, his]: [&Asks<'_>; 2]) {
        let node = self.node;
        let name: &'static str = ["", "nfs-1", "nfs-2", "nfs-3"][usize::try_from(node).unwrap()];
        let size = next_size();
        let parts = [(0, content(size).into_bytes())];
        let sent = now_ms();
        let write = async move |nfs: kiseki_client::remote_nfs::v4::Nfs4Client| {
            nfs.write_named_at_offsets(name, &parts).await
        };
        hers.at(node, write).await.expect("written");
        self.note(("nfs4", "write", "alice"), size, "done", sent);
        let read = async move |nfs: kiseki_client::remote_nfs::v4::Nfs4Client| {
            nfs.read_by_name(name, 1 << 16).await
        };
        let got = hers.at(node, read).await.expect("read");
        assert_eq!(got.len() as u64, size);
        self.note(("nfs4", "read", "alice"), size, "done", sent);
        let got = his.at(node, read).await;
        assert!(refused(&got), "{got:?}");
        // The read of 64 bytes, the write of one, and the removal.
        assert_eq!(over_v3(his, node, name).await, [13; 3]);
        assert_eq!(over_v3(hers, node, name).await, [0; 3]);
    }

    async fn on_a_mount(&mut self, token: &str) {
        let file = rights_file(token);
        let mounted = mount_showing(self.w, self.node, OWNER, "default", Some(file.path())).await;
        let mount = mounted.expect("a mount");
        let (size, path) = (
            next_size(),
            mount.path().join(format!("mount-{}", self.node)),
        );
        let sent = now_ms();
        let written = on_mount(move || {
            let mut file = std::fs::File::create(&path)?;
            std::io::Write::write_all(&mut file, content(size).as_bytes())?;
            file.sync_all()
        });
        written.await.expect("written");
        // A mount works by the native API.
        self.note(("native", "write", "alice"), size, "done", sent);
    }
}

#[when("Alice stores and reads what is hers over every protocol at every node, and Bob is refused")]
async fn when_every_protocol(w: &mut KisekiWorld) {
    let provider = w.people.provider.as_ref().expect("a provider");
    let tokens = ["alice", "bob"].map(|who| provider.token(who));
    let [alice, bob] = [&*tokens[0], &*tokens[1]];
    let [hers, his] = [
        certificate_from(w, alice).await.expect("a certificate"),
        certificate_from(w, bob).await.expect("a certificate"),
    ];
    let mut asked = Vec::new();
    for node in NODES {
        let asked_there = Vec::new();
        let mut at = AtNode {
            w,
            node,
            asked: asked_there,
        };
        at.over_s3([alice, bob]).await;
        at.over_native([alice, bob]).await;
        let asks = [&hers, &his].map(|dir| Asks::of(w, dir.path()));
        at.over_nfs([&asks[0], &asks[1]]).await;
        at.on_a_mount(alice).await;
        asked.append(&mut at.asked);
    }
    w.people.asked.asked = asked;
}

#[then("within 60 seconds the tenant's admin finds each of these on record once, with who it was")]
async fn then_each_is_on_record(w: &mut KisekiWorld) {
    let trail = complete_trail(w, COUNTS).await;
    all_on_record(&w.people.asked.asked, &trail);
    assert_eq!(trail.gaps, [], "nothing is missing");
    for node in NODES {
        for (who, outcome, sizes) in [
            // Whoever is refused has read nothing. The write is of one byte.
            (
                "bob",
                "not-permitted",
                [("read", 0), ("write", 1), ("delete", 0)],
            ),
            ("alice", "done", [("read", 64), ("write", 1), ("delete", 0)]),
        ] {
            for (operation, bytes) in sizes {
                let one = serde_json::json!([node, "nfs3", operation, outcome, bytes, who]);
                let of_it = |record: &&serde_json::Value| {
                    let said = ["node", "surface", "operation", "outcome", "bytes"];
                    let said = said.map(|field| record[field].clone());
                    let who = record["identity"]["subject"].clone();
                    serde_json::json!([said[0], said[1], said[2], said[3], said[4], who]) == one
                };
                let found = trail.records.iter().filter(of_it).count();
                assert_eq!(found, 1, "I-NG7: {one}");
            }
        }
    }
}

#[then("the admin of another tenant finds none of them")]
async fn then_not_by_others(w: &mut KisekiWorld) {
    let other = trail(w, uuid::Uuid::new_v4()).expect("an answer");
    assert!(other.records.is_empty(), "I-T1: {other:?}");
}

#[when("anyone of the tenant that NFS serves may do everything")]
async fn when_open(w: &mut KisekiWorld) {
    w.s3_keys = S3Keys::about(&OWNER.to_string(), "default");
    set_rights(w, OPEN);
}

/// Clients that store and read at every node until they are told to stop.
pub(super) struct Load {
    stop: Arc<AtomicBool>,
    /// So many requests were done.
    pub(super) served: Arc<AtomicUsize>,
    clients: Vec<JoinHandle<Vec<Asked>>>,
}

/// As the record of it says how it ended. Whether a write that ended with an error of the
/// server took effect, the server cannot tell.
fn outcome_of(status: reqwest::StatusCode) -> Option<&'static str> {
    match status.as_u16() {
        200 => Some("done"),
        // No room: nothing was stored, and the server knows it.
        507 => Some("failed"),
        500..600 => Some("unknown"),
        _ => None,
    }
}

impl Load {
    pub(super) fn start(w: &KisekiWorld) -> Self {
        Self::of_sizes(w, next_size, Duration::ZERO)
    }

    /// Each request has the size that `next` gives, no two of them the same. A client waits for
    /// `pause` between two objects.
    pub(super) fn of_sizes(
        w: &KisekiWorld,
        next: impl Fn() -> u64 + Clone + Send + 'static,
        pause: Duration,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicUsize::new(0));
        let https = tenant_https(cluster(w), OrgId(OWNER)).expect("a client");
        let mut clients = Vec::new();
        for node in NODES {
            let port = cluster(w).node(node).ports.s3_http;
            for _ in 0..3 {
                let (stop, https, next) = (Arc::clone(&stop), https.clone(), next.clone());
                let done = Arc::clone(&done);
                clients.push(tokio::spawn(async move {
                    let mut asked = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let size = next();
                        let url = format!("https://localhost:{port}/default/load-{size}");
                        for operation in ["write", "read"] {
                            let request = match operation {
                                "write" => https.put(&url).body(content(size)),
                                _ => https.get(&url),
                            };
                            let sent = now_ms();
                            let answer = request.timeout(Duration::from_secs(30)).send().await;
                            let answer = match answer {
                                Ok(answer) => {
                                    let status = answer.status();
                                    answer.bytes().await.map(|_| status)
                                }
                                Err(why) => Err(why),
                            };
                            let served = answer.as_ref().is_ok_and(|status| status.is_success());
                            // Only a read that is served has a size to know it by. So those
                            // that end with an error are writes.
                            if operation == "write" || served {
                                asked.push(Asked {
                                    node,
                                    what: ("s3", operation, None),
                                    bytes: size,
                                    outcome: answer.ok().and_then(outcome_of),
                                    ms: [sent, now_ms()],
                                });
                            }
                            done.fetch_add(usize::from(served), Ordering::Relaxed);
                            if !served {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                break;
                            }
                        }
                        tokio::time::sleep(pause).await;
                    }
                    asked
                }));
            }
        }
        Self {
            stop,
            served: done,
            clients,
        }
    }

    /// For some seconds, and until enough was done meanwhile, however slow the machine is.
    pub(super) async fn for_a_while(&self) {
        let (before, until) = (self.served.load(Ordering::Relaxed), Instant::now() + COUNTS);
        tokio::time::sleep(A_WHILE).await;
        loop {
            let since = self.served.load(Ordering::Relaxed) - before;
            if since >= 50 {
                return;
            }
            assert!(Instant::now() < until, "only {since} requests were served");
            let ended = self
                .clients
                .iter()
                .any(tokio::task::JoinHandle::is_finished);
            assert!(!ended, "a client gave up");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub(super) async fn end(self, w: &mut KisekiWorld) {
        self.stop.store(true, Ordering::Relaxed);
        for client in self.clients {
            let asked = client.await.expect("a client");
            w.people.asked.asked.extend(asked);
        }
    }
}

fn nodes(w: &mut KisekiWorld) -> &mut crate::steps::cluster_harness::ClusterHarness {
    w.cluster.cluster_guard.as_mut().expect("a cluster")
}

const A_WHILE: Duration = Duration::from_secs(3);

#[when(regex = r"^clients store and read at every node, and node-(\d+) is told to stop meanwhile$")]
async fn when_stopped(w: &mut KisekiWorld, node: u64) {
    let load = Load::start(w);
    load.for_a_while().await;
    nodes(w).stop_node(node).await.expect("stopped");
    load.end(w).await;
    nodes(w).restart_node(node).await.expect("started");
}

#[when(regex = r"^clients store and read at every node, and node-(\d+) is killed meanwhile$")]
async fn when_killed(w: &mut KisekiWorld, node: u64) {
    let load = Load::start(w);
    load.for_a_while().await;
    w.people.asked.killed = Some((node, now_ms()));
    nodes(w).kill_node(node).await.expect("killed");
    load.for_a_while().await;
    load.end(w).await;
    nodes(w).restart_node(node).await.expect("started");
}

/// Whatever that node does then, it does without the group that keeps the records.
#[when(
    regex = r"^clients store and read at every node, and node-(\d+) hears nothing from the others for a while$"
)]
async fn when_alone(w: &mut KisekiWorld, node: u64) {
    let load = Load::start(w);
    load.for_a_while().await;
    let others = NODES.into_iter().filter(|other| *other != node);
    for other in others.clone() {
        cluster(w).freeze(other);
    }
    tokio::time::sleep(A_WHILE).await;
    for other in others {
        cluster(w).thaw(other);
    }
    load.for_a_while().await;
    load.end(w).await;
    nodes(w).wait_for_quorum(COUNTS).await.expect("a leader");
}

#[then(
    "within 60 seconds every answer is on record once, or the node that was killed has a gap there"
)]
async fn then_no_answer_without(w: &mut KisekiWorld) {
    let trail = complete_trail(w, COUNTS).await;
    let Clients { asked, killed } = &w.people.asked;
    all_on_record(asked, &trail);
    let (node, at) = killed.expect("one was killed");
    let [(of, [from, to])] = trail.gaps[..] else {
        panic!("one gap: {:?}", trail.gaps);
    };
    assert_eq!(of, node, "nobody else lost anything");
    // A record is on the node's disk within a second or so.
    assert!(
        from + 5_000 > at && at <= to,
        "from {from} to {to}, killed at {at}"
    );
}

/// Which node's records are missing, and from when to when.
pub(in crate::steps) fn gaps_in_the_audit_log(
    w: &KisekiWorld,
) -> Result<Vec<(u64, [u64; 2])>, String> {
    trail(w, OWNER).map(|trail| trail.gaps)
}
