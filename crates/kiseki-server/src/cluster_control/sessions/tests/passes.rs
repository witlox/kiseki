//! ADR-059 D3: a pass for NFS is given as a key is, and ends as one does.

use kiseki_gateway::nfs_pass::{GivenPass, NoPass};
use kiseki_transport::nfs_pass::ShownPass;

use super::*;

const KEY: [u8; 32] = [3; 32];

async fn give(there: &There, seconds: Option<u64>) -> Result<GivenPass, NotGiven> {
    let token = there.signer.token_of(ISSUER, "k", "alice");
    let asked = (KEY, seconds);
    there.s3.give_pass(TENANT, &token, asked, || NOW).await
}

async fn given(there: &There) -> ShownPass {
    let given = give(there, None).await.ok().unwrap();
    let (pass, key) = (given.pass, KEY);
    ShownPass { pass, key }
}

async fn judged(there: &There, shown: &ShownPass, now: u64) -> Result<Requester, NoPass> {
    let judged = there.s3.judged(TENANT, shown, || now).await;
    judged.map(|(who, _)| who)
}

/// `I-Acc1`: it is for whom the provider vouched, with their key, on the tenant's files.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_acts_for_whom_the_provider_vouched_for() {
    let there = There::new().await;
    let shown = given(&there).await;
    let alice = Requester::identified(TENANT, person("alice"));
    assert_eq!(
        there.s3.judged(TENANT, &shown, || NOW).await,
        Ok((alice, NOW + 3600))
    );
    let anothers_key = ShownPass {
        key: [4; 32],
        ..shown.clone()
    };
    assert_eq!(judged(&there, &anothers_key, NOW).await, Err(NoPass::Over));

    // I-A7, and I-Acc8: what vouched, and not whom.
    let trail = there.trail.is.lock().clone();
    let [(ControlAuditAction::GiveNfsPass { tenant, id, .. }, AuditPhase::Applied)] = &trail[..]
    else {
        panic!("one pass, and not {trail:?}");
    };
    assert!(*tenant == TENANT && id.starts_with("KN"));
    assert!(!format!("{trail:?}").contains("alice"));
}

/// Another tenant's files are not served for it, and nobody is asked about that tenant.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_is_of_its_tenant() {
    let there = There::new().await;
    there.enter(OTHER).await;
    let shown = given(&there).await;
    let other = there.s3.judged(OTHER, &shown, || NOW).await;
    assert_eq!(other, Err(NoPass::Over));
    assert!(!there.keyserver.asked.lock().contains(&OTHER));
    // Every tenant has the same root here, and the tenant is sealed too.
    let (mut pass, _) = kiseki_gateway::tenant_key_cache::read_pass(&shown.pass).unwrap();
    pass[16] ^= OTHERS;
    let pass = URL_SAFE_NO_PAD.encode(pass);
    let moved = ShownPass { pass, ..shown };
    let other = there.s3.judged(OTHER, &moved, || NOW).await;
    assert_eq!(other, Err(NoPass::Over));
}

/// What was given for S3 is nothing here, and the other way round.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_is_no_session_token() {
    let there = There::new().await;
    let key = there.gives(TENANT, "alice", None).await.ok().unwrap();
    let shown = given(&there).await;
    let found = there.s3.find(&key.id, Some(&shown.pass)).await;
    assert_eq!(found.err(), Some(NoKey::Token));
    for pass in [key.session, String::new(), "A".repeat(MAX_TOKEN + 4)] {
        let shown = ShownPass { pass, key: KEY };
        assert_eq!(judged(&there, &shown, NOW).await, Err(NoPass::Over));
    }
}

/// One that this cluster made and that would count, but for its length: whoever connects
/// makes the node work for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_pass_is_not_opened() {
    let there = There::new().await;
    let shown = given(&there).await;
    let keys = there.s3.tenant_keys.tenant(TENANT).await.unwrap();
    let (sealed, _) = kiseki_gateway::tenant_key_cache::read_pass(&shown.pass).unwrap();
    let what = keys.open_pass(&sealed).unwrap();
    let mut pass: kiseki_control::idp::session::Pass = postcard::from_bytes(&what).unwrap();
    for (long, holds) in [(1, true), (4096, false)] {
        pass.session.who.groups = vec!["g".repeat(long)].into();
        let what = postcard::to_allocvec(&pass).unwrap();
        let pass = keys.seal_pass(TENANT, &what).unwrap();
        let shown = ShownPass { pass, key: KEY };
        assert_eq!(judged(&there, &shown, NOW).await.is_ok(), holds, "{long}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pass_does_not_outlive_its_token() {
    let there = There::new().await;
    // The token is good for an hour.
    for (asked, lives) in [(None, 3600), (Some(900), 900), (Some(7200), 3600)] {
        let given = give(&there, asked).await.ok().unwrap();
        assert_eq!((given.expires, &given.who), (NOW + lives, &person("alice")));
        let (pass, key) = (given.pass, KEY);
        let shown = ShownPass { pass, key };
        assert!(judged(&there, &shown, NOW + lives - 1).await.is_ok());
        let late = judged(&there, &shown, NOW + lives).await;
        assert_eq!(late, Err(NoPass::Over));
    }
}

/// `I-Acc9`, `I-K15`: it ends with what it rests on, and with the tenant's keys.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_ends_with_what_it_rests_on() {
    let there = There::new().await;
    let shown = given(&there).await;
    there.change(TENANT, Change::End { issuer: None }).await;
    assert_eq!(judged(&there, &shown, NOW).await, Err(NoPass::Over));

    let there = There::new().await;
    let shown = given(&there).await;
    there.late.store(2, SeqCst);
    there.keyserver.shredded.store(true, SeqCst);
    assert_eq!(give(&there, None).await.err(), Some(NotGiven::Refused));
    there.late.store(60, SeqCst);
    assert_eq!(judged(&there, &shown, NOW).await, Err(NoPass::Over));
}

/// Neither is one that nobody would hear of, or that no certificate should have in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_that_cannot_be_recorded_is_not_given() {
    let there = There::new().await;
    let groups: Vec<String> = (0..60).map(|n| format!("{n:0>60}")).collect();
    let groups: Vec<&str> = groups.iter().map(String::as_str).collect();
    let token = there.signer.token_in(ISSUER, "k", "alice", &groups);
    let given = there.s3.give_pass(TENANT, &token, (KEY, None), || NOW);
    assert_eq!(given.await.err(), Some(NotGiven::TooLong));
    there.trail.fails.store(true, SeqCst);
    assert_eq!(give(&there, None).await.err(), Some(NotGiven::Unavailable));
}

/// F-Acc1: a node that is cut off gives none. Those there are count while its copy may be
/// used, and one that is newer than that copy is not judged.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_cut_off_gives_no_pass() {
    let there = There::new().await;
    let shown = given(&there).await;
    let ahead = There::new().await;
    let key_is_gone = Change::TakeAway {
        issuer: ISSUER.into(),
        key: "k".into(),
    };
    ahead.change(TENANT, key_is_gone).await;
    ahead.enter(TENANT).await;
    let newer = given(&ahead).await;
    let stopped = there.admin.store.raft().shutdown().await;
    stopped.expect("shut down");
    assert!(judged(&there, &shown, NOW).await.is_ok());
    let unknown = judged(&there, &newer, NOW).await;
    assert_eq!(unknown, Err(NoPass::Unavailable));
    assert_eq!(give(&there, None).await.err(), Some(NotGiven::Unavailable));
}
