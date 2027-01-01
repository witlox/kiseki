//! Filling, checking and recording a proposal: what a node believes of a keyserver, and what not.

use kiseki_control::own_keys::OwnKeyAtNode as _;
use kiseki_proto::v1 as pb;
use tonic::{Code, Status};

use super::super::filling::KeyGroup;
use super::super::known::{may_be, CannotTell, Known, Records, When};
use super::with_vault::{there, There};
use super::*;

const SECRET: [u8; 32] = [8; 32];

/// A keyserver that says what it is told to.
#[derive(Default)]
struct Keyserver {
    says: Mutex<pb::GetOwnKeyResponse>,
}

#[async_trait::async_trait]
impl KeyGroup for Keyserver {
    async fn there(&self, tenant: OrgId) -> Result<pb::GetOwnKeyResponse, Status> {
        assert_eq!(tenant, TENANT);
        Ok(self.says.lock().unwrap().clone())
    }

    async fn fill(&self, filled: pb::FillOwnKeyRequest) -> Result<(), Status> {
        assert_eq!(filled.secret, SECRET);
        let mut says = self.says.lock().unwrap();
        let proposal = says.proposal.as_mut().expect("a proposal");
        assert_eq!(filled.id, proposal.id);
        proposal.wrapped_share = filled.wrapped_share;
        proposal.check = filled.check;
        Ok(())
    }
}

/// What was recorded, as the control plane has it.
#[derive(Default)]
struct Recorded {
    shares: Mutex<Option<Vec<[u8; 32]>>>,
    /// How long the last one has been there.
    since: Mutex<Duration>,
    /// Recorded, and this node has not heard of it.
    later: Mutex<Option<[u8; 32]>>,
    cannot_tell: Mutex<bool>,
    asked: Mutex<Vec<When>>,
}

impl Recorded {
    fn with(shares: &[[u8; 32]]) -> Arc<Self> {
        let recorded = Self::default();
        *recorded.shares.lock().unwrap() = Some(shares.to_vec());
        Arc::new(recorded)
    }
}

#[async_trait::async_trait]
impl Known for Recorded {
    async fn shares(&self, _: OrgId, when: When) -> Result<Option<Vec<[u8; 32]>>, CannotTell> {
        self.asked.lock().unwrap().push(when);
        if *self.cannot_tell.lock().unwrap() {
            return Err(CannotTell);
        }
        let mut shares = self.shares.lock().unwrap();
        if let (When::Now, Some(shares)) = (when, shares.as_mut()) {
            shares.extend(self.later.lock().unwrap().take());
        }
        Ok(shares.clone())
    }
}

#[async_trait::async_trait]
impl Records for Recorded {
    async fn ready(&self) -> Result<(), Status> {
        Ok(())
    }

    async fn record(&self, tenant: OrgId, check: [u8; 32]) -> Result<Duration, Status> {
        assert_eq!(tenant, TENANT);
        let mut shares = self.shares.lock().unwrap();
        shares.get_or_insert_default().push(check);
        Ok(*self.since.lock().unwrap())
    }
}

struct Node {
    at: There,
    group: Arc<Keyserver>,
    recorded: Arc<Recorded>,
    fills: Filling,
}

const ID: Uuid = Uuid::from_u128(5);

impl Node {
    async fn new(recorded: Arc<Recorded>) -> Self {
        let at = there().await;
        let (_, keys) = with_a_provider();
        let group = Arc::new(Keyserver::default());
        group.says.lock().unwrap().proposal = Some(pb::OwnKeyProposal {
            id: ID.as_bytes().to_vec(),
            config: Some((&at.config).into()),
            ..Default::default()
        });
        let fills = Filling {
            vault: Arc::clone(&at.client),
            keys,
            group: Arc::clone(&group) as _,
            known: Arc::clone(&recorded) as _,
            records: Some(Arc::clone(&recorded) as _),
            ttl: Duration::from_secs(40),
            me: "node-1".into(),
        };
        Self {
            at,
            group,
            recorded,
            fills,
        }
    }

    /// The keyserver says that the tenant has keys, with `share` in force, under the same
    /// configuration as the proposal.
    fn has_keys_with(&self, shares: &[Share]) {
        let mut says = self.group.says.lock().unwrap();
        says.has_keys = true;
        says.adopted = (1u128..)
            .zip(shares)
            .map(|(id, share)| pb::OwnKeyInForce {
                id: Uuid::from_u128(id).as_bytes().to_vec(),
                config: Some((&self.at.config).into()),
                wrapped_share: share.wrapped.clone(),
                check: share.check.to_vec(),
                since_ms: 1,
            })
            .collect();
    }

    async fn fill(&self) -> Result<[u8; 32], Status> {
        let digest = self.at.config.digest();
        let filled = self.fills.fill(TENANT, ID, digest, SECRET).await?;
        assert_eq!(filled.node, "node-1");
        Ok(filled.check)
    }

    async fn check(&self) -> Result<[u8; 32], Status> {
        let digest = self.at.config.digest();
        let checked = self.fills.check(TENANT, ID, digest).await?;
        Ok(checked.check)
    }

    async fn record(&self, check: [u8; 32]) -> Result<Duration, Status> {
        let digest = self.at.config.digest();
        self.fills.record(TENANT, ID, digest, check).await
    }

    fn wrapped_share(&self) -> Vec<u8> {
        let says = self.group.says.lock().unwrap();
        says.proposal.as_ref().unwrap().wrapped_share.clone()
    }
}

fn is_refused<T: std::fmt::Debug>(answer: Result<T, Status>, why: &str) {
    let refused = answer.unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused}");
    assert!(refused.message().contains(why), "{refused}");
}

/// Two fills for a tenant without keys: each has a share of its own, which another node opens.
#[tokio::test]
async fn a_tenant_without_keys_gets_a_new_share() {
    let node = Node::new(Recorded::with(&[])).await;
    let one = node.fill().await.unwrap();
    assert_eq!(node.check().await.unwrap(), one);
    // A minute until every node has heard of it, what it then holds for 40 s, and 5 s more.
    for (since, settles) in [(0, 105), (100, 5), (1000, 0)] {
        *node.recorded.since.lock().unwrap() = Duration::from_secs(since);
        *node.recorded.shares.lock().unwrap() = None;
        let left = node.record(one).await.unwrap();
        assert_eq!(left, Duration::from_secs(settles));
    }
    assert_eq!(*node.recorded.shares.lock().unwrap(), Some(vec![one]));
    let two = node.fill().await.unwrap();
    assert_ne!(one, two);
    is_refused(node.record(one).await, "another share");
    // It was tried out before it went to the group.
    assert!(node.at.vault.asked("decrypt") >= 4);
}

/// Who runs a keyserver would have the tenant's share for good.
#[tokio::test]
async fn a_share_that_nobody_recorded_is_not_wrapped_for_the_tenant() {
    let node = Node::new(Recorded::with(&[])).await;
    let of_the_keyserver = node.at.wrapped().await;
    node.has_keys_with(std::slice::from_ref(&of_the_keyserver));
    is_refused(node.fill().await, "recorded");
    assert!(node.wrapped_share().is_empty(), "the group got nothing");

    // Recorded, it is the tenant's, and stays.
    let recorded = Recorded::with(&[of_the_keyserver.check]);
    let node = Node::new(recorded).await;
    node.has_keys_with(&[node.at.wrapped().await]);
    assert_eq!(node.fill().await.unwrap(), of_the_keyserver.check);
    assert_eq!(*node.recorded.asked.lock().unwrap(), [When::Now]);

    *node.recorded.cannot_tell.lock().unwrap() = true;
    let refused = node.fill().await.unwrap_err();
    assert_eq!(refused.code(), Code::Unavailable);
    // A server of one node has nowhere to record one.
    let alone = Node::new(Arc::default()).await;
    alone.has_keys_with(&[alone.at.wrapped().await]);
    assert_eq!(alone.fill().await.unwrap(), of_the_keyserver.check);
}

/// The key in force was destroyed, and the one before it is still there.
#[tokio::test]
async fn an_earlier_configuration_opens_the_share_too() {
    let check = check_of(TENANT, &SHARE).unwrap();
    let node = Node::new(Recorded::with(&[check])).await;
    let good = node.at.wrapped().await;
    let gone = Share {
        wrapped: b"vault:v1:gone".to_vec(),
        check,
    };
    node.has_keys_with(&[good, gone.clone()]);
    assert_eq!(node.fill().await.unwrap(), check);
    node.has_keys_with(&[gone]);
    is_refused(node.fill().await, "opens with no configuration");
}

/// Who runs a keyserver could put a key of its own there.
#[tokio::test]
async fn another_configuration_than_the_admins_is_refused() {
    let node = Node::new(Recorded::with(&[])).await;
    let (other, secret) = ([0; 32], SECRET);
    let why = "another configuration";
    is_refused(node.fills.fill(TENANT, ID, other, secret).await, why);
    node.fill().await.unwrap();
    is_refused(node.fills.check(TENANT, ID, other).await, why);
    let check = check_of(TENANT, &SHARE).unwrap();
    is_refused(node.fills.record(TENANT, ID, other, check).await, why);
    let (digest, id) = (node.at.config.digest(), Uuid::from_u128(6));
    let why = "no such proposal";
    is_refused(node.fills.fill(TENANT, id, digest, secret).await, why);
}

#[tokio::test]
async fn the_second_node_finds_what_was_not_wrapped() {
    let node = Node::new(Recorded::with(&[])).await;
    is_refused(node.check().await, "no node has filled");
    let check = node.fill().await.unwrap();
    let set = |wrapped: Vec<u8>, check: [u8; 32]| {
        let mut says = node.group.says.lock().unwrap();
        let proposal = says.proposal.as_mut().unwrap();
        (proposal.wrapped_share, proposal.check) = (wrapped, check.to_vec());
    };
    let wrapped = node.wrapped_share();
    set(b"vault:v1:rubbish".to_vec(), check);
    is_refused(node.check().await, "the provider refused");
    set(wrapped, [1; 32]);
    is_refused(node.check().await, "not the tenant's share");
}

/// `I-K17`, `I-K18`.
#[tokio::test]
async fn a_provider_has_to_be_permitted_and_to_heed_what_a_share_is_bound_to() {
    let node = Node::new(Recorded::with(&[])).await;
    node.at.vault.state().keys.insert("share".into(), false);
    is_refused(node.fill().await, "associated data");
    assert!(node.wrapped_share().is_empty(), "the group got nothing");

    let mut config = node.at.config.clone();
    config.address = "https://elsewhere.example".into();
    let mut says = node.group.says.lock().unwrap().clone();
    says.proposal.as_mut().unwrap().config = Some((&config).into());
    *node.group.says.lock().unwrap() = says;
    let digest = config.digest();
    let why = "does not permit the host";
    is_refused(node.fills.fill(TENANT, ID, digest, SECRET).await, why);
    is_refused(node.fills.check(TENANT, ID, digest).await, why);
}

/// What a keyserver says is in force, and when a node uses it.
#[tokio::test]
async fn keys_come_only_with_a_share_that_was_recorded() {
    let (ours, other) = (adopted(1), check_of(OTHER, &SHARE).unwrap());
    let check = ours.share.check;
    let may = |recorded: Arc<Recorded>, own: Option<Adopted>| async move {
        may_be(recorded.as_ref(), TENANT, own.as_ref(), When::Recent).await
    };
    for (recorded, own, used) in [
        (&[][..], None, true),
        (&[check][..], None, false),
        (&[check][..], Some(ours.clone()), true),
        (&[other, check][..], Some(ours.clone()), true),
        (&[other][..], Some(ours.clone()), false),
        (&[][..], Some(ours.clone()), false),
    ] {
        let said = may(Recorded::with(recorded), own.clone()).await;
        assert_eq!(said, Ok(used), "{recorded:?} {own:?}");
    }
    // A server of one node.
    assert_eq!(may(Arc::default(), Some(ours.clone())).await, Ok(true));
    // Recorded a moment ago.
    let recorded = Recorded::with(&[]);
    *recorded.later.lock().unwrap() = Some(check);
    assert_eq!(may(Arc::clone(&recorded), Some(ours)).await, Ok(true));
    let asked = [When::Recent, When::Now];
    assert_eq!(*recorded.asked.lock().unwrap(), asked);

    *recorded.cannot_tell.lock().unwrap() = true;
    assert_eq!(may(recorded, None).await, Err(CannotTell));
}
