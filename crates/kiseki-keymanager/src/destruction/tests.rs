use super::*;

const THIS: Uuid = Uuid::from_u128(1);
const HOUR: Duration = Duration::from_secs(3600);

/// A storage cluster by its addresses.
#[derive(Default)]
struct Cluster {
    known: Vec<String>,
    at: BTreeMap<String, Result<Said, String>>,
    slow: Option<String>,
    asked: Mutex<Vec<String>>,
}

#[tonic::async_trait]
impl Storage for Cluster {
    fn known(&self) -> &[String] {
        &self.known
    }

    async fn ask(&self, addr: &str, retirement: Uuid) -> Result<Said, String> {
        assert_eq!(retirement, THIS);
        self.asked.lock().unwrap().push(addr.to_owned());
        if self.slow.as_deref() == Some(addr) {
            tokio::time::sleep(HOUR).await;
        }
        let said = self.at.get(addr).cloned();
        said.unwrap_or_else(|| Err("refused".into()))
    }
}

fn at(node: u64) -> String {
    format!("n{node}:9100")
}

fn named(node: u64) -> Named {
    Named {
        node,
        addr: Some(at(node)),
    }
}

/// Three nodes that each know the others, and have nothing. One of them is configured.
fn three() -> Cluster {
    let said = |node| Said {
        node,
        fabric: format!("node-{node}"),
        nodes: (1..=3)
            .map(|n| Named {
                addr: named(n).addr.filter(|_| n != node),
                ..named(n)
            })
            .collect(),
        has: Some((false, HOUR)),
    };
    Cluster {
        known: vec![at(1)],
        at: (1..=3).map(|n| (at(n), Ok(said(n)))).collect(),
        ..Cluster::default()
    }
}

impl Cluster {
    fn said(&mut self, node: u64) -> &mut Said {
        self.at.get_mut(&at(node)).unwrap().as_mut().unwrap()
    }
}

fn nobody_asks() -> Askers {
    Askers::new(Duration::ZERO)
}

async fn against(cluster: &Cluster) -> String {
    let checked = check(cluster, &nobody_asks(), THIS, false).await;
    checked.expect_err("the keys are still needed")
}

#[tokio::test(start_paused = true)]
async fn each_node_that_another_names_is_asked_once_and_says_so_itself() {
    let cluster = three();
    assert_eq!(check(&cluster, &nobody_asks(), THIS, false).await, Ok(()));
    let mut asked = cluster.asked.lock().unwrap().clone();
    asked.sort();
    assert_eq!(asked, [at(1), at(2), at(3)]);
}

#[tokio::test(start_paused = true)]
async fn one_node_that_does_not_say_that_it_has_nothing_is_enough() {
    let too_old = LASTS + Duration::from_millis(1);
    for (has, why) in [
        (Some((true, HOUR)), "has something"),
        (None, "not counted"),
        (Some((false, too_old)), "too old"),
    ] {
        let mut cluster = three();
        cluster.said(3).has = has;
        let said = against(&cluster).await;
        assert!(said.starts_with("node 3: ") && said.contains(why), "{said}");
    }
    let mut cluster = three();
    cluster.said(3).has = Some((false, LASTS));
    assert_eq!(check(&cluster, &nobody_asks(), THIS, false).await, Ok(()));
}

#[tokio::test(start_paused = true)]
async fn a_node_that_cannot_be_asked_stands_in_the_way() {
    let mut cluster = three();
    cluster.at.remove(&at(3));
    let said = against(&cluster).await;
    assert!(said.contains("node 3: no answer from n3:9100"), "{said}");

    let mut cluster = three();
    cluster.slow = Some(at(2));
    let begun = Instant::now();
    let said = against(&cluster).await;
    assert!(said.contains("n2:9100: no answer in time"), "{said}");
    assert_eq!(begun.elapsed(), LIMIT);

    // The configured ones too, whoever they are.
    let mut cluster = three();
    cluster.known.push("old:9100".into());
    let said = against(&cluster).await;
    assert!(said.contains("no answer from old:9100"), "{said}");
}

/// Only one of the nodes knows of it, and not where it is.
#[tokio::test(start_paused = true)]
async fn a_node_that_nobody_can_find_stands_in_the_way_until_it_is_configured() {
    let mut cluster = three();
    cluster.said(2).nodes.push(Named {
        node: 4,
        addr: None,
    });
    let said = against(&cluster).await;
    assert!(said.contains("node 4: nobody knows where"), "{said}");
    let fourth = Said {
        node: 4,
        fabric: "node-4".into(),
        ..cluster.said(1).clone()
    };
    cluster.at.insert(at(4), Ok(fourth));
    cluster.known.push(at(4));
    assert_eq!(check(&cluster, &nobody_asks(), THIS, false).await, Ok(()));
}

/// One node with a stolen certificate says that it is another one, which has something.
#[tokio::test(start_paused = true)]
async fn nobody_speaks_for_another_node() {
    let mut cluster = three();
    cluster.said(3).has = Some((true, HOUR));
    let liar = Said {
        node: 3,
        fabric: "node-2".into(),
        nodes: Vec::new(),
        has: Some((false, HOUR)),
    };
    // It is asked first, and is where it says that node 3 is.
    cluster.at.insert("liar:9100".into(), Ok(liar));
    cluster.known = vec!["liar:9100".into(), at(1)];
    let said = against(&cluster).await;
    assert!(
        said.contains("something under these keys (n3:9100)"),
        "{said}"
    );
    assert!(said.contains("node-2 answers as node 3"), "{said}");
    // The true one cannot be reached: what the other one says is not its word.
    cluster.at.remove(&at(3));
    let said = against(&cluster).await;
    assert!(said.contains("no answer from n3:9100"), "{said}");

    // At the place where the others say that node 3 is, another node answers.
    let mut cluster = three();
    cluster.said(3).node = 2;
    cluster.said(3).fabric = "node-2".into();
    let said = against(&cluster).await;
    assert!(said.contains("node 3: node 2 answers at n3:9100"), "{said}");

    // One certificate for two nodes.
    let mut cluster = three();
    cluster.said(3).fabric = "node-2".into();
    let said = against(&cluster).await;
    assert!(
        said.contains("node-2 answers as node 2, and node-2 as node 3"),
        "{said}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_retirement_that_does_not_go_on_or_a_cluster_of_nobody_destroys_nothing() {
    let cancelled = check(&three(), &nobody_asks(), THIS, true).await;
    assert_eq!(cancelled, Err("the retirement does not go on".into()));
    let nobody = check(&Nobody, &nobody_asks(), THIS, false).await;
    assert_eq!(nobody, Err("no storage node has answered".into()));
}

#[tokio::test(start_paused = true)]
async fn a_node_that_asks_for_keys_and_did_not_answer_stands_in_the_way() {
    let askers = nobody_asks();
    let asks = |id: Option<&str>| askers.asks(id.map(str::to_owned));
    asks(Some("node-1"));
    asks(Some("node-3"));
    let cluster = three();
    assert_eq!(check(&cluster, &askers, THIS, false).await, Ok(()));
    // One that was evicted and still runs.
    asks(Some("node-4"));
    let said = check(&cluster, &askers, THIS, false).await.unwrap_err();
    assert!(said.contains("node-4 asks for keys"), "{said}");
    tokio::time::advance(REMEMBERS.saturating_sub(Duration::from_secs(1))).await;
    assert!(check(&cluster, &askers, THIS, false).await.is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(check(&cluster, &askers, THIS, false).await, Ok(()));
    asks(None);
    let said = check(&cluster, &askers, THIS, false).await.unwrap_err();
    assert!(said.contains("more than one fabric id"), "{said}");
}

#[tokio::test(start_paused = true)]
async fn a_keyserver_that_has_just_started_does_not_know_who_asks() {
    let askers = Askers::new(KNOWS_AFTER);
    tokio::time::advance(KNOWS_AFTER.saturating_sub(Duration::from_secs(1))).await;
    let said = check(&three(), &askers, THIS, false).await.unwrap_err();
    assert!(said.contains("has to run for 10 minutes"), "{said}");
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(check(&three(), &askers, THIS, false).await, Ok(()));
}

/// By the certificate, whatever else it says.
#[test]
fn a_keyserver_is_no_node_and_a_certificate_of_two_nodes_is_nobody_known() {
    let leaf = |ids: &[&str]| {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        let uris = ids.iter().map(|id| {
            let uri = format!("spiffe://cluster/{id}");
            rcgen::SanType::URI(rcgen::string::Ia5String::try_from(uri).unwrap())
        });
        params.subject_alt_names = uris.collect();
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().der().to_vec()
    };
    let askers = Askers::new(Duration::ZERO);
    let asked = || {
        askers
            .last
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    askers.note(&leaf(&["keyserver/ks-1"]));
    assert_eq!(asked(), [None::<String>; 0]);
    askers.note(&leaf(&["fabric/node-1"]));
    assert_eq!(asked(), [Some("node-1".to_owned())]);
    askers.note(&leaf(&["fabric/node-2", "fabric/node-3"]));
    assert_eq!(asked(), [None, Some("node-1".to_owned())]);
}

/// It would have the keyserver ask for ever.
#[tokio::test(start_paused = true)]
async fn a_node_that_names_too_many_others_ends_it() {
    let mut cluster = three();
    cluster.said(1).nodes.extend((10..10_000).map(named));
    let said = against(&cluster).await;
    assert!(said.contains(" more"), "{said}");
    assert_eq!(cluster.asked.lock().unwrap().len(), AT_MOST);
}
