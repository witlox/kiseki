use parking_lot::Mutex;

use super::*;

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(1));
const OTHER: OrgId = OrgId(uuid::Uuid::from_u128(2));

/// Only [`TENANT`] is limited.
struct Fixed(Mutex<Ops>);

#[async_trait::async_trait]
impl RateSource for Fixed {
    async fn limits(&self, tenant: OrgId) -> Option<Ops> {
        (tenant == TENANT).then(|| *self.0.lock())
    }
}

const fn ops(data: u64, metadata: u64) -> Ops {
    Ops { data, metadata }
}

/// One node, and its clock.
struct Node {
    limits: Arc<Fixed>,
    rates: Arc<Rates>,
    began: Instant,
}

impl Node {
    fn with(limits: Ops) -> Self {
        let limits = Arc::new(Fixed(Mutex::new(limits)));
        Self {
            rates: Rates::new(Arc::clone(&limits) as _),
            limits,
            began: Instant::now(),
        }
    }

    fn at(&self, ms: u64) -> Instant {
        self.began + Duration::from_millis(ms)
    }

    fn hears(&self, ms: u64, nodes: u64, asked: Ops) {
        let asked = HashMap::from([(TENANT, asked)]);
        let here = self.rates.state.lock().asked(self.at(ms));
        self.rates.heard_at(here, nodes, asked, self.at(ms));
    }

    async fn one(&self, ms: u64, operation: Operation, counts: Counts) -> bool {
        let at = self.at(ms);
        let let_in = self.rates.let_in_at(TENANT, operation, counts, || at);
        let_in.await
    }

    /// How many of `asked` reads are let in at that time.
    async fn reads(&self, ms: u64, asked: u64) -> u64 {
        let mut let_in = 0;
        for _ in 0..asked {
            let_in += u64::from(self.one(ms, Operation::Read, Counts::Yes).await);
        }
        let_in
    }

    fn asked(&self, ms: u64) -> Ops {
        let asked = self.rates.state.lock().asked(self.at(ms));
        asked.get(&TENANT).copied().unwrap_or_default()
    }
}

#[tokio::test]
async fn a_second_has_what_the_limit_says() {
    let node = Node::with(ops(5, 0));
    assert_eq!(node.reads(0, 20).await, 5);
    assert_eq!(node.reads(999, 20).await, 0);
    assert_eq!(node.reads(1000, 20).await, 5);
    // What was not used is not kept.
    assert_eq!(node.reads(9000, 20).await, 5);
    assert_eq!(node.reads(10_500, 2).await, 2);
    assert_eq!(node.reads(11_000, 20).await, 5);
}

#[tokio::test]
async fn each_kind_has_its_own_limit_and_so_has_each_tenant() {
    let node = Node::with(ops(1, 2));
    for data in [
        Operation::Read,
        Operation::Write,
        Operation::UploadPart,
        Operation::CompleteUpload,
        Operation::ReadSealed,
    ] {
        let ms = 2000 * data as u64;
        assert!(node.one(ms, data, Counts::Yes).await, "{data:?}");
        assert!(!node.one(ms, Operation::Read, Counts::Yes).await);
        for metadata in [Operation::List, Operation::Delete] {
            assert!(node.one(ms, metadata, Counts::Yes).await);
        }
        assert!(!node.one(ms, Operation::Look, Counts::Yes).await);
    }
    for _ in 0..10 {
        let let_in = node.rates.let_in(OTHER, Operation::Read, Counts::Yes);
        assert!(let_in.await);
    }
    let only_data = Node::with(ops(1, 0));
    for _ in 0..10 {
        assert!(only_data.one(0, Operation::Look, Counts::Yes).await);
    }
}

/// Somebody else in the tenant reads as much as they may: who only looks, or removes something,
/// does not wait for that.
#[tokio::test]
async fn a_rate_that_is_used_up_does_not_keep_out_the_other_kind() {
    let node = Node::with(ops(4, 5));
    assert_eq!(node.reads(0, 20).await, 4);
    for _ in 0..5 {
        assert!(node.one(1, Operation::Delete, Counts::Yes).await);
    }
    assert!(!node.one(1, Operation::Delete, Counts::Yes).await);
}

/// Who has shown nothing is not the tenant.
#[tokio::test]
async fn who_is_turned_away_takes_nothing_from_the_tenant() {
    let node = Node::with(ops(4, 0));
    for _ in 0..100 {
        assert!(node.one(0, Operation::Read, Counts::Not).await);
    }
    assert_eq!(node.asked(1000), Ops::default());
    assert_eq!(node.reads(0, 20).await, 4);
}

/// What was let in before the limit was lowered is not taken off what comes after.
#[tokio::test]
async fn another_limit_holds_from_the_next_second_on() {
    let node = Node::with(ops(1000, 0));
    assert_eq!(node.reads(0, 1000).await, 1000);
    *node.limits.0.lock() = ops(3, 0);
    assert_eq!(node.reads(500, 9).await, 0);
    assert_eq!(node.reads(1000, 9).await, 3);
    *node.limits.0.lock() = ops(0, 1);
    assert_eq!(node.reads(2500, 9).await, 9);
    *node.limits.0.lock() = ops(3, 0);
    assert_eq!(node.reads(4000, 9).await, 3);
}

/// `wants` of each node in the second. Each node hears of the others at some time of its own in
/// each second. How many are let in, by second.
async fn cluster(
    limit: u64,
    seconds: u64,
    nodes: usize,
    wants: impl Fn(u64, usize) -> u64,
) -> Vec<u64> {
    let all: Vec<_> = (0..nodes).map(|_| Node::with(ops(limit, 0))).collect();
    let mut let_in = Vec::new();
    for second in 0..seconds {
        let mut now = 0;
        for tenth in 0..10 {
            let ms = second * 1000 + tenth * 100;
            for (i, node) in all.iter().enumerate() {
                if i as u64 % 10 == tenth {
                    let asked = all.iter().map(|n| n.asked(ms).data);
                    let others = asked.sum::<u64>() - node.asked(ms).data;
                    node.hears(ms, nodes as u64 - 1, ops(others, 0));
                }
                now += node.reads(ms + 50, wants(second, i).div_ceil(10)).await;
            }
        }
        let_in.push(now);
    }
    let_in
}

/// They ask for more than they may, all the time.
#[tokio::test]
async fn the_shares_of_all_nodes_are_the_limit() {
    for (limit, wants) in [
        (90, vec![100, 100, 100]),
        (90, vec![200, 30, 0]),
        (90, vec![500, 0, 0]),
        // Less than one for each.
        (2, vec![50, 50, 50]),
        (1, vec![90, 0, 30]),
        (300, vec![100; 30]),
    ] {
        let let_in = cluster(limit, 13, wants.len(), |_, node| wants[node]).await;
        let sum: u64 = let_in[3..].iter().sum();
        let all = limit * 10;
        // A node that nobody asks keeps a little.
        assert!(sum <= all + 3, "{sum} of {all} for {wants:?}");
        assert!(sum * 100 >= all * 85, "{sum} of {all} for {wants:?}");
    }
}

/// Everybody begins at the same time, and rests before the others have heard of it.
#[tokio::test]
async fn who_comes_and_goes_gets_about_the_limit() {
    for nodes in [3, 10, 50] {
        let limit = 1000;
        let wants = |second: u64, _| if second % 4 < 2 { 1000 } else { 0 };
        let sum: u64 = cluster(limit, 40, nodes, wants).await.iter().sum();
        // They do not hear of each other at the same moment.
        assert!(sum <= limit * 42, "{sum} at {nodes} nodes");
    }
}

/// One node is asked, for less than the limit.
#[tokio::test]
async fn a_tenant_below_its_limit_is_let_in_however_many_nodes_there_are() {
    for (nodes, limit, wants) in [
        (10, 100, 50),
        (100, 100, 50),
        (100, 20, 10),
        (100, 1000, 500),
    ] {
        let of_one = |_, node| if node == 0 { wants } else { 0 };
        let let_in = cluster(limit, 13, nodes, of_one).await;
        let sum: u64 = let_in[3..].iter().sum();
        assert_eq!(sum, wants * 10, "{nodes} nodes, {limit}: {let_in:?}");
    }
}

#[tokio::test]
async fn a_tenant_that_begins_is_let_in_though_its_share_is_less_than_one() {
    let node = Node::with(ops(1, 0));
    let mut let_in = Vec::new();
    // The others are asked for so much that this one has next to nothing.
    for second in 0..80 {
        node.hears(second * 1000, 4, ops(1_000_000, 0));
        if [0, 1, 2, 70, 71].contains(&second) {
            let_in.push(node.reads(second * 1000, 3).await);
        }
    }
    assert_eq!(let_in, [1, 0, 0, 1, 0]);
}

/// Of each kind for itself.
#[tokio::test]
async fn who_has_not_read_for_a_while_begins_with_one_though_they_look() {
    let node = Node::with(ops(1, 10));
    let mut let_in = Vec::new();
    for second in 0..=178 {
        let ms = second * 1000;
        node.hears(ms, 4, ops(1_000_000, 0));
        node.one(ms, Operation::Look, Counts::Yes).await;
        if [0, 59, 118, 178].contains(&second) {
            let_in.push(node.reads(ms, 2).await);
        }
    }
    assert_eq!(let_in, [1, 0, 0, 1]);
}

/// What comes along is let in, and those that come after it find less room.
#[tokio::test]
async fn what_comes_along_counts() {
    let node = Node::with(ops(0, 3));
    assert!(node.one(0, Operation::Delete, Counts::Yes).await);
    for _ in 0..4 {
        assert!(node.one(0, Operation::Look, Counts::Along).await);
    }
    assert!(!node.one(0, Operation::Look, Counts::Yes).await);
    assert_eq!(node.asked(1000), ops(0, 6));
    // It is not owed.
    assert!(node.one(1000, Operation::Look, Counts::Yes).await);
}

/// The nodes that nobody asks do not take its room away.
#[tokio::test]
async fn a_tenant_at_one_node_has_nearly_all_of_its_limit() {
    let of_one = |_, node| if node == 0 { 200 } else { 0 };
    let let_in = cluster(100, 13, 100, of_one).await;
    let sum: u64 = let_in[3..].iter().sum();
    assert!((980..=1000).contains(&sum), "{let_in:?}");
}

/// Each request goes to another node, as behind a load balancer.
#[tokio::test]
async fn a_tenant_below_its_limit_may_ask_any_node() {
    for (nodes, limit, asks) in [(100, 100, 50), (20, 20, 5), (10, 10, 5), (10, 1000, 900)] {
        let (mut asked, mut let_in) = (0, 0);
        let mut random = 1_u64;
        let all: Vec<_> = (0..nodes).map(|_| Node::with(ops(limit, 0))).collect();
        for second in 0..60 {
            let ms = second * 1000;
            let of: Vec<_> = all.iter().map(|n| n.asked(ms).data).collect();
            for (node, here) in all.iter().zip(&of) {
                node.hears(ms, nodes - 1, ops(of.iter().sum::<u64>() - here, 0));
            }
            for _ in 0..asks {
                // Any numbers without a pattern.
                random = random
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                let node = usize::try_from((random >> 33) % nodes).unwrap();
                asked += 1;
                let_in += all[node].reads(ms + 1, 1).await;
            }
        }
        assert!(
            let_in * 100 >= asked * 70,
            "{let_in} of {asked}: {nodes} nodes, {limit}"
        );
    }
}

/// It is cut off, or they are.
#[tokio::test]
async fn a_node_that_hears_nothing_any_more_goes_by_the_whole_limit() {
    let node = Node::with(ops(40, 0));
    node.hears(0, 3, ops(1_000_000, 0));
    // The first after a while.
    assert_eq!(node.reads(2900, 100).await, 1);
    assert_eq!(node.reads(3000, 100).await, 40);
}

#[tokio::test]
async fn the_others_hear_what_was_asked_with_what_was_refused() {
    let node = Node::with(ops(2, 0));
    node.reads(0, 9).await;
    node.one(0, Operation::Look, Counts::Yes).await;
    // The second is not over.
    assert_eq!(node.asked(900), Ops::default());
    assert_eq!(node.asked(1100), ops(9, 1));
    node.reads(1200, 4).await;
    assert_eq!(node.asked(1300), ops(9, 1));
    assert_eq!(node.asked(2100), ops(4, 0));
    assert_eq!(node.asked(3100), Ops::default());
    assert_eq!(node.rates.state.lock().tenants.len(), 1);
    assert_eq!(node.asked(70_000), Ops::default());
    assert_eq!(node.rates.state.lock().tenants.len(), 0);
}

#[tokio::test]
async fn the_largest_limit_is_none_that_overflows() {
    let node = Node::with(ops(u64::MAX, u64::MAX));
    for ms in [0, 1000, 5_000_000_000] {
        node.hears(ms, u64::MAX, ops(u64::MAX, u64::MAX));
        node.one(ms, Operation::Read, Counts::Yes).await;
    }
    assert_eq!(node.reads(6_000_000_000, 5).await, 5);
}
