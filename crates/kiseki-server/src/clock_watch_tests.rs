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
        clocks: Arc::default(),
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

/// Asks until `clock` says what is right, as the server goes on asking: on a busy machine a node may
/// take longer for an answer than it is given.
async fn look_until(
    watch: &ClockWatch,
    detector: &mut ClockSkewDetector,
    clock: &Clock,
    right: impl Fn(Option<u64>) -> bool,
) -> Option<u64> {
    for _ in 0..20 {
        watch.look(detector).await;
        if right(clock()) {
            break;
        }
    }
    clock()
}

/// ADR-010 T5: six years are counted with a clock that most of the others agree with, and one
/// that leaps after that ends nothing. Silence is no agreement.
#[tokio::test]
async fn years_are_counted_with_what_most_nodes_agree_on() {
    let (right, ahead) = (node(0).await, node(3_600_000).await);
    let mut detector = ClockSkewDetector::with_defaults();
    let of = |others: &[&String]| watch((2..).zip(others.iter().map(|a| (*a).clone())).collect());

    let disagree = [
        vec![&ahead],
        vec![&right, &ahead],
        vec![&right, &ahead, &ahead],
    ];
    for others in disagree {
        let watch = of(&others);
        watch.look(&mut detector).await;
        assert_eq!(
            watch.clocks.agreed.now_ms(),
            None,
            "{} others",
            others.len()
        );
    }
    let silent = free_addr();
    let watch = of(&[&right, &silent]);
    watch.look(&mut detector).await;
    assert_eq!(watch.clocks.agreed.now_ms(), None, "one of two answered");

    for others in [vec![], vec![&right], vec![&right, &right, &ahead]] {
        let watch = of(&others);
        let clock = to_end_years(Some(Arc::clone(&watch.clocks)));
        assert_eq!(clock(), None, "nobody was asked yet");
        let agreed = look_until(&watch, &mut detector, &clock, |ms| ms.is_some()).await;
        let agreed = agreed.expect("they agree");
        assert!(clock_ms().abs_diff(agreed) < 1_000);
    }
}

/// The clock was a year ahead when it was read, and was put right before the others answered.
#[test]
fn nobody_agrees_with_a_time_that_was_taken_back() {
    const YEAR: u64 = 365 * 24 * 3_600_000;
    let mut detector = ClockSkewDetector::with_defaults();
    let now = clock_ms();
    assert!(!agrees(&mut detector, now + YEAR, (2, now + 5, now + 5)));
    assert!(agrees(&mut detector, now, (2, now + 5, now + 5)));
    assert!(!agrees(&mut detector, now, (2, now + YEAR, now + 5)));
}

/// What they agreed on goes on from there, whatever this node's clock says by then, for a minute.
#[test]
fn what_was_agreed_on_holds_for_a_minute() {
    let told = Told::default();
    let ago = |secs| Instant::now().checked_sub(Duration::from_secs(secs));
    told.tell(ago(50).expect("up for a minute"), 1_000);
    let now = told.now_ms().expect("still");
    assert!((51_000..52_000).contains(&now), "{now}");
    told.tell(ago(61).expect("up for a minute"), 1_000);
    assert_eq!(told.now_ms(), None);
    assert!(to_end_years(None)().is_some(), "a node alone");
}

/// T5: what a tenant ends is over since the time in the middle of those that the nodes tell, this
/// one's included. Of two that differ the later one counts, as nothing may leave too early. From
/// none of the others there is no time.
#[tokio::test]
async fn years_begin_at_the_time_in_the_middle() {
    const HOUR: u64 = 3_600_000;
    let (right, ahead) = (node(0).await, node(3_600_000).await);
    let (behind, silent) = (node(-3_600_000).await, free_addr());
    let mut detector = ClockSkewDetector::with_defaults();
    let cases = [
        (vec![], Some(HOUR)),
        (vec![&right], Some(HOUR)),
        (vec![&ahead], Some(2 * HOUR)),
        (vec![&behind], Some(HOUR)),
        (vec![&ahead, &ahead], Some(2 * HOUR)),
        (vec![&ahead, &right], Some(HOUR)),
        (vec![&ahead, &behind], Some(HOUR)),
        (vec![&behind, &behind], Some(0)),
        (vec![&ahead, &silent], Some(2 * HOUR)),
        (vec![&silent], None),
        (vec![&silent, &silent], None),
    ];
    for (i, (others, wanted)) in cases.into_iter().enumerate() {
        let watch = watch((2..).zip(others.into_iter().cloned()).collect());
        let clock = to_begin_years(Arc::clone(&watch.clocks));
        assert_eq!(clock(), None, "nobody was asked yet");
        // An hour ago is 0. The clock goes on between two looks, so nothing may depend on an exact 0.
        let now = |ms: Option<u64>| ms.map(|ms| ms + 2 * HOUR - clock_ms());
        let right = |ms| match (now(ms), wanted) {
            (Some(now), Some(wanted)) => now.abs_diff(wanted + HOUR) < 1_000,
            (now, wanted) => now == wanted,
        };
        let ms = look_until(&watch, &mut detector, &clock, right).await;
        assert!(right(ms), "{i}: {:?}", now(ms));
    }
}
