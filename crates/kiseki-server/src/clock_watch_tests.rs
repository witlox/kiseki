use kiseki_raft::tcp_transport::RaftRpcListener;

use super::*;

fn free_addr() -> String {
    let free = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    free.local_addr().expect("bound").to_string()
}

/// A node that answers for a clock that is `ahead_ms` ahead of the real one, or behind.
async fn node(ahead_ms: i64) -> String {
    let addr = free_addr();
    let listener = RaftRpcListener::new(addr.clone(), None);
    let listener = listener.bind().await.expect("bind");
    let others: ShardDispatch = Arc::new(|tag: &str, _: &[u8]| {
        let clock = tag == CLOCK_TAG;
        Box::pin(async move {
            assert!(!clock, "answered before");
            DispatchOutcome::UnknownTag
        })
    });
    let honest = answering(others);
    let answers: ShardDispatch = Arc::new(move |tag: &str, payload: &[u8]| {
        let said = honest(tag, payload);
        Box::pin(async move {
            let DispatchOutcome::Ok(bytes) = said.await else {
                return DispatchOutcome::UnknownTag;
            };
            let ms: u64 = postcard::from_bytes(&bytes).expect("a clock");
            let ms = ms.saturating_add_signed(ahead_ms);
            DispatchOutcome::Ok(postcard::to_stdvec(&ms).expect("encodes"))
        })
    });
    listener
        .registry()
        .register_aux(CONTROL_RAFT_GROUP_ID, answers);
    tokio::spawn(listener.run());
    addr
}

fn watch(others: Vec<(u64, String)>) -> ClockWatch {
    ClockWatch {
        others: Box::new(move || others.clone()),
    }
}

/// I-T6: each node is asked, and what they said is shown. One that gives no answer is not taken
/// for one whose clock is right; one that left the cluster does not count.
#[tokio::test]
async fn the_clocks_of_the_other_nodes_are_compared_with_this_ones() {
    let there = vec![
        (2, node(20_000).await),
        (3, node(0).await),
        (4, node(-7_000).await),
    ];
    let mut detector = ClockSkewDetector::with_defaults();
    watch(there.clone()).look(&mut detector).await;
    let skews: Vec<(u64, u64)> = detector
        .peers_with_skew()
        .map(|(peer, skew)| (peer, (skew + Duration::from_millis(500)).as_secs()))
        .collect();
    assert_eq!(skews, vec![(2, 20), (3, 0), (4, 7)]);
    assert_eq!(detector.severity(), SkewSeverity::Critical);
    assert!(detector.own_clock_is_off(), "two of three differ");
    let shown = |peer: &str| skew_gauge().with_label_values(&[peer]).get();
    assert!((shown("2") - 20.0).abs() < 1.0);
    assert_eq!(unsync_gauge().get(), 1);

    let silent = vec![(2, free_addr()), there[1].clone()];
    watch(silent).look(&mut detector).await;
    assert_eq!(
        detector.severity(),
        SkewSeverity::Critical,
        "it said no more"
    );
    assert!((shown("2") - 20.0).abs() < 1.0);
    assert_eq!(unsync_gauge().get(), 0, "one of two differs");

    let honest = vec![(2, node(0).await), there[1].clone()];
    watch(honest).look(&mut detector).await;
    assert_eq!(detector.severity(), SkewSeverity::Normal);

    watch(vec![there[1].clone()]).look(&mut detector).await;
    let peers: Vec<u64> = detector.peers_with_skew().map(|(peer, _)| peer).collect();
    assert_eq!(peers, vec![3]);
    let shown: Vec<String> = prometheus::core::Collector::collect(skew_gauge())
        .iter()
        .flat_map(prometheus::proto::MetricFamily::get_metric)
        .map(|m| m.get_label()[0].value().to_owned())
        .collect();
    assert_eq!(shown, ["3"]);
}
