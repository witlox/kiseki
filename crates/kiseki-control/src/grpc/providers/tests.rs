use kiseki_common::ids::OrgId;
use kiseki_proto::v1::control_service_server::ControlService as _;
use pb::change_identity_providers_request as ask;
use tonic::Code;
use uuid::Uuid;

use super::super::authz::CallerRole;
use super::super::control_service::action_audit_tests::{by, fixture, Trail, TENANT};
use super::super::rights::tests::Kept as Registry;
use super::*;
use crate::idp::tests::{published, Signer};

const ADMIN: &str = "tenant t admin CN=bob";
const ISSUER: &str = "https://login.example.org/tenant";

fn with() -> (ControlGrpc, Arc<Trail>, Arc<Registry>) {
    let (svc, trail) = fixture();
    let kept = Arc::new(Registry::default());
    (svc.with_rights(Arc::clone(&kept) as _), trail, kept)
}

fn admin<T>(body: T) -> Request<T> {
    by(CallerRole::Tenant(TENANT), ADMIN, body)
}

fn provider() -> pb::IdentityProvider {
    pb::IdentityProvider {
        issuer: ISSUER.into(),
        audience: "kiseki".into(),
        groups_claim: "roles".into(),
        group_prefix: "kiseki-".into(),
        required: vec![pb::RequiredClaim {
            claim: "hd".into(),
            value: "example.org".into(),
        }],
    }
}

fn enter(provider: pb::IdentityProvider, key_set: String) -> Asked {
    Asked::Enter(ask::Enter {
        provider: Some(provider),
        key_set,
        bring_back: false,
    })
}

async fn change(svc: &ControlGrpc, change: Asked) -> Result<String, Code> {
    change_seeing(svc, change, "").await
}

async fn change_seeing(svc: &ControlGrpc, change: Asked, seen: &str) -> Result<String, Code> {
    let asked = pb::ChangeIdentityProvidersRequest {
        change: Some(change),
        replaces: seen.into(),
    };
    let asked = svc.change_identity_providers(admin(asked));
    let answer = asked.await.map_err(|e| e.code())?;
    Ok(answer.into_inner().change)
}

async fn listed(svc: &ControlGrpc) -> pb::ListIdentityProvidersResponse {
    let asked = svc.list_identity_providers(admin(pb::ListIdentityProvidersRequest {}));
    asked.await.unwrap().into_inner()
}

#[tokio::test]
async fn a_provider_is_shown_as_it_was_entered() {
    let (svc, trail, _) = with();
    assert_eq!(
        listed(&svc).await,
        pb::ListIdentityProvidersResponse::default()
    );
    let (one, two) = (Signer::ec(), Signer::ec());
    let set = published(&[("k1", &one), ("k2", &two)]);
    let by = change(&svc, enter(provider(), set)).await.unwrap();
    let recorded = ControlAuditAction::ChangeProviders {
        tenant: TENANT,
        what: ProviderChange::Enter,
    };
    assert_eq!(trail.one(ADMIN), recorded);
    let shown = pb::list_identity_providers_response::Entered {
        provider: Some(provider()),
        key_ids: vec!["k1".into(), "k2".into()],
        removed_key_ids: Vec::new(),
        ended: None,
    };
    let now = listed(&svc).await;
    assert_eq!((now.providers, &now.change), (vec![shown], &by));

    // Without keys, those that are there stay. Without a claim for the groups it is
    // the usual one.
    let mut plain = provider();
    plain.groups_claim.clear();
    let plain = enter(plain, String::new());
    change_seeing(&svc, plain, &by).await.unwrap();
    let now = listed(&svc).await.providers.remove(0);
    assert_eq!(now.key_ids, ["k1", "k2"]);
    assert_eq!(now.provider.unwrap().groups_claim, "groups");
}

/// Whoever writes over a provider has seen it as it is, or would undo what another admin
/// did: a condition is gone, a stolen key is back.
#[tokio::test]
async fn a_provider_is_replaced_by_somebody_who_saw_it() {
    let (svc, _, _) = with();
    let [one, two] = [Signer::ec(), Signer::ec()];
    let set = || published(&[("k1", &one), ("k2", &two)]);
    let again = || enter(provider(), set());
    let first = change(&svc, again()).await.unwrap();
    let take = Asked::TakeAwayKey(ask::TakeAwayKey {
        issuer: ISSUER.into(),
        key_id: "k1".into(),
    });
    let refused = Err(Code::FailedPrecondition);
    let not_yet = change_seeing(&svc, take.clone(), &Uuid::nil().to_string()).await;
    assert_eq!(not_yet, refused);
    let second = change_seeing(&svc, take, &first).await.unwrap();

    // Without the key that was taken away: that alone would be refused.
    let rest = || enter(provider(), published(&[("k2", &two)]));
    for seen in ["", &first] {
        assert_eq!(change_seeing(&svc, rest(), seen).await, refused, "{seen}");
    }
    let second = change_seeing(&svc, rest(), &second).await.unwrap();
    let no_id = change_seeing(&svc, again(), "x").await;
    assert_eq!(no_id, Err(Code::InvalidArgument));
    // They have seen it, and still have to say that the key is to come back.
    assert_eq!(change_seeing(&svc, again(), &second).await, refused);
    let Asked::Enter(mut back) = again() else {
        unreachable!("it enters one")
    };
    back.bring_back = true;
    let back = Asked::Enter(back);
    change_seeing(&svc, back, &second).await.unwrap();
    let now = listed(&svc).await.providers.remove(0);
    assert_eq!(now.key_ids, ["k1", "k2"]);

    // Another one takes nobody's place.
    let mut other = provider();
    other.issuer = "https://b.org".into();
    change(&svc, enter(other, set())).await.unwrap();
}

#[tokio::test]
async fn each_change_does_what_it_says_and_is_recorded() {
    let (svc, trail, _) = with();
    let [one, two, three] = [Signer::ec(), Signer::ec(), Signer::ec()];
    let set = published(&[("k1", &one), ("k2", &two)]);
    change(&svc, enter(provider(), set)).await.unwrap();
    let issuer = || ISSUER.to_owned();
    let later = published(&[("k1", &one), ("k2", &two), ("k3", &three)]);
    let (key_id, key_set) = ("k1".to_owned(), later);
    let changes = [
        (
            Asked::TakeAwayKey(ask::TakeAwayKey {
                issuer: issuer(),
                key_id,
            }),
            ProviderChange::TakeAwayKey,
        ),
        (
            Asked::Published(ask::Published {
                issuer: issuer(),
                key_set,
            }),
            ProviderChange::Keys,
        ),
        (
            Asked::EndSessions(ask::EndSessions::default()),
            ProviderChange::EndSessions,
        ),
    ];
    for (asked, what) in changes {
        trail.seen.lock().unwrap().clear();
        change(&svc, asked).await.unwrap();
        let tenant = TENANT;
        assert_eq!(
            trail.one(ADMIN),
            ControlAuditAction::ChangeProviders { tenant, what }
        );
    }
    let now = listed(&svc).await.providers.remove(0);
    assert_eq!(now.key_ids, ["k2", "k3"]);
    assert_eq!(now.removed_key_ids, ["k1"]);
    assert!(now.ended.is_some());

    let remove = || Asked::Remove(ask::Remove { issuer: issuer() });
    change(&svc, remove()).await.unwrap();
    // That there was one can still be told: the tenant is not open to everybody again.
    let now = listed(&svc).await;
    assert!(now.providers.is_empty() && !now.change.is_empty());
    assert_eq!(change(&svc, remove()).await, Err(Code::NotFound));
}

#[tokio::test]
async fn what_cannot_be_used_is_refused() {
    let (svc, _, _) = with();
    let signer = Signer::ec();
    let set = || published(&[("k1", &signer)]);
    let mut insecure = provider();
    insecure.issuer = "http://login.example.org".into();
    let mut for_anybody = provider();
    for_anybody.audience.clear();
    for asked in [
        enter(insecure, set()),
        enter(for_anybody, set()),
        enter(provider(), String::new()),
        enter(provider(), "<html>".into()),
        Asked::Enter(ask::Enter::default()),
        Asked::Published(ask::Published {
            issuer: ISSUER.into(),
            key_set: String::new(),
        }),
    ] {
        let answer = change(&svc, asked.clone()).await;
        assert_eq!(answer, Err(Code::InvalidArgument), "{asked:?}");
    }
    let nothing =
        svc.change_identity_providers(admin(pb::ChangeIdentityProvidersRequest::default()));
    assert_eq!(nothing.await.unwrap_err().code(), Code::InvalidArgument);
    assert_eq!(
        listed(&svc).await,
        pb::ListIdentityProvidersResponse::default()
    );
}

/// Whoever says whose word counts can be anybody in the tenant (`I-T4`, `I-Auth6`).
#[tokio::test]
async fn only_the_tenants_admin_has_to_do_with_its_providers() {
    let (svc, trail, _) = with();
    let signer = Signer::ec();
    let asked = || pb::ChangeIdentityProvidersRequest {
        change: Some(enter(provider(), published(&[("k1", &signer)]))),
        replaces: String::new(),
    };
    for role in [
        CallerRole::ClusterAdmin,
        CallerRole::Sre,
        CallerRole::Unknown,
    ] {
        let list = by(role, "x", pb::ListIdentityProvidersRequest {});
        let list = svc.list_identity_providers(list).await.map(drop);
        let change = svc.change_identity_providers(by(role, "x", asked()));
        for refused in [list, change.await.map(drop)] {
            assert_eq!(refused.unwrap_err().code(), Code::PermissionDenied);
        }
    }
    assert!(trail.seen.lock().unwrap().is_empty());
    svc.change_identity_providers(admin(asked())).await.unwrap();
    let other = CallerRole::Tenant(OrgId(Uuid::from_u128(8)));
    let list = by(other, "x", pb::ListIdentityProvidersRequest {});
    let of_other = svc.list_identity_providers(list).await.unwrap();
    assert_eq!(
        of_other.into_inner(),
        pb::ListIdentityProvidersResponse::default()
    );
}
