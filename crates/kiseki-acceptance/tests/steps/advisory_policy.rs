//! Steps for who switches the advisory service off, and how much a tenant may ask (ADR-021 §14,
//! I-WA7, I-WA12), with real servers and `kiseki-admin`.

use std::time::{Duration, Instant};

use cucumber::{given, then, when};
use kiseki_common::ids::OrgId;
use kiseki_proto::v1 as pb;
use pb::declare_workflow_response::Outcome as Declared;
use pb::hint::Body;
use pb::AdvisoryErrorCode as Why;
use tonic::Code;

use super::multi_node::cluster;
use super::multi_node_admin::tenant_audit_events;
use super::native_gateway::{register_namespace_via_s3, tenant_https};
use super::s3_keys::{self, admin_with};
use super::telemetry::{follow, Telemetry, Tenant, PATIENCE};
use crate::KisekiWorld;

/// As the admin of `tenant`, or as a cluster admin if there is none.
fn advisory(
    w: &KisekiWorld,
    tenant: Option<uuid::Uuid>,
    words: &[&str],
) -> Result<serde_json::Value, String> {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let cert = match tenant {
        Some(tenant) => certs.mint_tenant_admin_cert(&tenant.to_string()),
        None => certs.mint_admin_cert("alice"),
    };
    let cluster = tenant.is_none().then_some("--cluster");
    let words = ["advisory"].into_iter().chain(words.iter().copied());
    let words: Vec<_> = words.chain(cluster).collect();
    admin_with(w, &cert, 0, &words)
}

/// Asks until every node says so; a node applies what the leader has committed a moment later.
async fn until<F>(what: &str, mut is_so: impl FnMut() -> F)
where
    F: std::future::Future<Output = Result<(), String>>,
{
    let deadline = Instant::now() + PATIENCE;
    while let Err(not) = is_so().await {
        assert!(Instant::now() < deadline, "{what}: {not}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Why there is no new workflow.
#[derive(Debug, PartialEq)]
enum Not {
    Refused(Why),
    /// The node may not know yet what holds, or have no audit log yet. It can be asked again.
    Told(String),
}

impl Tenant {
    /// What `node` says to a new workflow: that it is there, or why not.
    async fn begins(&self, w: &KisekiWorld, node: u64) -> Result<pb::WorkflowCorrelation, Not> {
        let mut service = Self::service(w, self.id, node).await;
        let answer = service.declare_workflow(Self::declaration()).await;
        let answer = answer.map_err(|why| Not::Told(why.to_string()))?;
        match answer.into_inner().outcome {
            Some(Declared::Success(made)) => Ok(super::telemetry::named(made.workflow_ref)),
            Some(Declared::Error(why)) => Err(Not::Refused(why.code())),
            None => panic!("neither"),
        }
    }

    /// As [`Self::begins`], and asks again while there is no answer.
    async fn begins_or_not(&self, w: &KisekiWorld, node: u64) -> Result<(), Why> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            match self.begins(w, node).await {
                Ok(_) => return Ok(()),
                Err(Not::Refused(why)) => return Err(why),
                Err(Not::Told(why)) => assert!(Instant::now() < deadline, "{why}"),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Every node says that the service is off for what is there, too. One where it is being
    /// switched off would look for the workflow.
    async fn is_off_everywhere(&self, w: &KisekiWorld) {
        for node in 1..=3 {
            until("the service is off", || async {
                let mut service = Self::service(w, self.id, node).await;
                let correlation = Some(self.workflow.clone());
                let ask = pb::GetWorkflowStatusRequest { correlation };
                let said = service.get_workflow_status(ask).await;
                let said = said.map_err(|e| e.to_string())?.into_inner().outcome;
                match said {
                    Some(pb::get_workflow_status_response::Outcome::Error(why))
                        if why.code() == Why::AdvisoryDisabled =>
                    {
                        Ok(())
                    }
                    other => Err(format!("node {node}: {other:?}")),
                }
            })
            .await;
        }
    }

    /// Every node refuses a new workflow because the service is off.
    async fn begins_nowhere(&self, w: &KisekiWorld) {
        for node in 1..=3 {
            until("a new workflow is refused", || async {
                match self.begins(w, node).await {
                    Err(Not::Refused(Why::AdvisoryDisabled)) => Ok(()),
                    other => Err(format!("node {node}: {other:?}")),
                }
            })
            .await;
        }
    }

    /// Whether the node that has the workflow serves it.
    async fn is_served(&self) -> Result<(), String> {
        let mut service = self.advisory.clone();
        let correlation = Some(self.workflow.clone());
        let ask = pb::GetWorkflowStatusRequest { correlation };
        match service.get_workflow_status(ask).await {
            Ok(told) => match told.into_inner().outcome {
                Some(pb::get_workflow_status_response::Outcome::Error(why)) => {
                    Err(format!("{:?}", why.code()))
                }
                _ => Ok(()),
            },
            Err(why) => Err(format!("{:?}", why.code())),
        }
    }

    /// Whether its workflow gets no other phase.
    async fn has_no_second_phase(&self) -> Result<(), String> {
        let mut service = self.advisory.clone();
        let ask = pb::PhaseAdvanceRequest {
            correlation: Some(self.workflow.clone()),
            next_phase_id: 1 + u64::try_from(self.told().len()).expect("few"),
            next_phase_tag: String::new(),
        };
        let said = service.phase_advance(ask).await;
        let said = said.map_err(|e| e.to_string())?.into_inner().outcome;
        match said {
            Some(pb::phase_advance_response::Outcome::Error(why))
                if why.code() == Why::BudgetExceeded =>
            {
                Ok(())
            }
            other => Err(format!("{other:?}")),
        }
    }

    /// What the data path at that node makes of the workflow's name on a write: `valid` or
    /// `invalid`.
    async fn write_counts_as(&self, w: &KisekiWorld) -> &'static str {
        let handle = &self.workflow.workflow_ref.as_ref().expect("named").handle;
        let handle = uuid::Uuid::from_slice(handle).expect("sixteen bytes");
        let https = tenant_https(cluster(w), OrgId(self.id)).expect("a client");
        let port = cluster(w).node(1).ports.s3_http;
        let url = format!("https://localhost:{port}/{}/one", self.bucket());
        let before = counted(w).await;
        until("the write is taken", || async {
            let put = https.put(&url).body("x");
            let put = put.header("x-kiseki-workflow-ref", handle.to_string());
            let answer = put.send().await.map_err(|e| e.to_string())?.status();
            answer.is_success().then_some(()).ok_or(answer.to_string())
        })
        .await;
        let after = counted(w).await;
        match [after[0] > before[0], after[1] > before[1]] {
            [true, false] => "valid",
            [false, true] => "invalid",
            _ => panic!("{before:?} {after:?}"),
        }
    }

    /// Puts an object, and gives its id.
    async fn object(&self, w: &KisekiWorld) -> String {
        let https = tenant_https(cluster(w), OrgId(self.id)).expect("a client");
        let port = cluster(w).node(1).ports.s3_http;
        let url = format!("https://localhost:{port}/{}/early", self.bucket());
        let deadline = Instant::now() + PATIENCE;
        loop {
            let answer = https.put(&url).body("x").send().await.expect("answered");
            if answer.status().is_success() {
                let etag = answer.headers()["etag"].to_str().expect("text");
                return etag.trim_matches('"').to_owned();
            }
            assert!(Instant::now() < deadline, "{}", answer.status());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// What the first node says to this one hint for `of`.
    async fn hints(&self, of: &pb::WorkflowCorrelation, body: Body) -> Result<(), Why> {
        let hint_id = vec![1; 16];
        let body = Some(body);
        let said = pb::AdvisoryClientMessage {
            correlation: Some(of.clone()),
            payload: Some(pb::advisory_client_message::Payload::Hint(pb::Hint {
                hint_id,
                body,
            })),
        };
        let deadline = Instant::now() + PATIENCE;
        loop {
            let mut service = self.advisory.clone();
            let one = futures::stream::iter([said.clone()]);
            let mut answers = match service.advisory_stream(one).await {
                Ok(answers) => answers.into_inner(),
                Err(why) => panic!("no stream: {why}"),
            };
            let answer = answers.message().await.expect("served").expect("an answer");
            let Some(pb::advisory_server_message::Payload::HintAck(ack)) = answer.payload else {
                panic!("no answer to a hint")
            };
            match (
                ack.outcome(),
                ack.error.as_ref().map(pb::AdvisoryError::code),
            ) {
                (pb::hint_ack::Outcome::Accepted, None) => return Ok(()),
                (pb::hint_ack::Outcome::Rejected, Some(why)) => return Err(why),
                // Only so many a second are refused with a reason.
                (pb::hint_ack::Outcome::Throttled, None) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                other => panic!("{other:?}"),
            }
        }
    }

    async fn wants(&self, of: &pb::WorkflowCorrelation, to: pb::Priority) -> Result<(), Why> {
        let priority = to.into();
        self.hints(of, Body::Priority(pb::PriorityHint { priority }))
            .await
    }

    /// Says that this object goes early.
    async fn is_early(&self, object: &str) -> Result<(), Why> {
        let value = object.to_owned();
        let asked = pb::RetentionIntentHint {
            intent: pb::RetentionIntent::Temp.into(),
            composition: Some(pb::CompositionId { value }),
        };
        self.hints(&self.workflow, Body::RetentionIntent(asked))
            .await
    }

    fn bucket(&self) -> String {
        format!("of-{}", self.id.simple())
    }

    /// Its audit log has a record with each of these, in this order.
    async fn has_on_record(&self, w: &KisekiWorld, wanted: &[&str]) {
        until("the records are there", || async {
            let events = tenant_audit_events(cluster(w).node(1), &self.id.to_string()).await;
            let texts = events
                .iter()
                .filter_map(|event| event["description"].as_str());
            let mut left = texts.clone();
            for one in wanted {
                if !left.any(|text| text.contains(one)) {
                    let seen: Vec<_> = texts.collect();
                    return Err(format!("no `{one}` in its place in {seen:?}"));
                }
            }
            Ok(())
        })
        .await;
    }
}

/// The writes that named a workflow, at the first node: valid and invalid.
async fn counted(w: &KisekiWorld) -> [f64; 2] {
    let all = super::telemetry::metrics(w).await;
    ["\"valid\"", "\"invalid\""].map(|result| {
        let is_it = |name: &str| name.contains("workflow_ref_writes") && name.contains(result);
        let of = all.iter().find(|(name, _)| is_it(name));
        of.map_or(0.0, |(_, number)| *number)
    })
}

#[given("two new tenants that each have a workflow, a listener and a bucket")]
async fn given_two(w: &mut KisekiWorld) {
    // Theirs alone, so that nothing of this is left for others who use the cluster.
    let mut both = Vec::new();
    for _ in 0..2 {
        let tenant = Tenant::of(w, uuid::Uuid::new_v4()).await;
        let bucket = tenant.bucket();
        s3_keys::anyone_makes_buckets(w, &tenant.id.to_string(), s3_keys::OPEN);
        let made = register_namespace_via_s3(cluster(w), &bucket, OrgId(tenant.id));
        made.await.expect("a bucket");
        tenant.until("anything", |told| told.len() >= 2).await;
        assert_eq!(tenant.write_counts_as(w).await, "valid");
        both.push(tenant);
    }
    w.telemetry = Telemetry(both);
}

#[when(
    regex = r"^the first one's admin (?:sets|then sets) the advisory service to (enabled|draining|disabled)$"
)]
async fn when_set(w: &mut KisekiWorld, state: String) {
    let first = w.telemetry.0[0].id;
    advisory(w, Some(first), &["state", &state]).expect("set");
    let shown = advisory(w, Some(first), &["show"]).expect("shown");
    assert_eq!(shown["set"]["state"], *state);
    assert_eq!(shown["in_force"]["state"], *state);
}

#[then("that admin cannot switch it off at once")]
async fn then_not_at_once(w: &mut KisekiWorld) {
    let first = w.telemetry.0[0].id;
    let refused = advisory(w, Some(first), &["state", "disabled"]).expect_err("refused");
    assert!(
        refused.contains("cannot be disabled after that"),
        "{refused}"
    );
    let shown = advisory(w, Some(first), &["show"]).expect("shown");
    assert_eq!(shown["in_force"]["state"], "enabled");
}

#[then("the first one's workflow goes on, and no node begins another one")]
async fn then_drains(w: &mut KisekiWorld) {
    let first = &w.telemetry.0[0];
    first.begins_nowhere(w).await;
    first.is_served().await.expect("it goes on");
    let more = first.told().len() + 2;
    first.until("more", |told| told.len() >= more).await;
    assert_eq!(first.write_counts_as(w).await, "valid");
}

#[then("nothing of the first one's is served, and its listener is told why")]
async fn then_off(w: &mut KisekiWorld) {
    let first = &w.telemetry.0[0];
    first.is_off_everywhere(w).await;
    first.begins_nowhere(w).await;
    let refused = first.is_served().await.expect_err("served");
    assert_eq!(refused, format!("{:?}", Why::AdvisoryDisabled));
    until("the listener is told", || async {
        let end = first.end.lock().expect("the end").clone();
        end.ok_or("it goes on".to_owned())
            .map(|end| assert_eq!(end.code(), Code::FailedPrecondition, "{end}"))
    })
    .await;
    let end = first.end.lock().expect("the end").clone().expect("an end");
    assert!(end.message().contains("subscription-revoked"), "{end}");
    let again = follow(&mut first.advisory.clone(), first.workflow.clone()).await;
    assert_eq!(
        again.err().map(|e| e.code()),
        Some(Code::FailedPrecondition)
    );
    assert_eq!(first.write_counts_as(w).await, "invalid");
}

#[then("the second one is served as before")]
async fn then_other(w: &mut KisekiWorld) {
    let second = &w.telemetry.0[1];
    second.is_served().await.expect("served");
    let more = second.told().len() + 2;
    second.until("more", |told| told.len() >= more).await;
    assert_eq!(second.write_counts_as(w).await, "valid");
    second.begins_or_not(w, 2).await.expect("a new one begins");
}

#[then("the first one's old workflow stays over, and a new one is served")]
async fn then_on_again(w: &mut KisekiWorld) {
    let first = &w.telemetry.0[0];
    until("a new one begins", || async {
        let begun = first.begins(w, 1).await;
        begun.map(|_| ()).map_err(|why| format!("{why:?}"))
    })
    .await;
    let refused = first.is_served().await.expect_err("the old one is back");
    assert_eq!(refused, format!("{:?}", Code::NotFound));
    assert_eq!(first.write_counts_as(w).await, "invalid");
}

#[then("the first one's audit log has each change, and the end of its workflow and its listener")]
async fn then_recorded(w: &mut KisekiWorld) {
    let first = &w.telemetry.0[0];
    // Asked for before anything ends. That it was done may be recorded after that.
    let state = |to: &str| format!("SetAdvisoryState of the tenant, {to}: requested");
    let (draining, disabled) = (state("draining"), state("disabled"));
    for end in [
        "end-workflow: the service was switched off",
        "subscription-revoked",
    ] {
        first.has_on_record(w, &[&draining, &disabled, end]).await;
    }
    first
        .has_on_record(w, &[&disabled, &state("enabled")])
        .await;
}

#[then("a tenant's admin gets no more than the cluster gives a tenant")]
async fn then_ceiling(w: &mut KisekiWorld) {
    let first = w.telemetry.0[0].id;
    let before = advisory(w, Some(first), &["show"]).expect("shown");
    for more in [
        "workflows=11",
        "hints=101",
        "phases=1025",
        "subscriptions=5",
    ] {
        // One that is allowed is with it, and is not set either.
        let refused = advisory(w, Some(first), &["limits", "hints=1", more]);
        let refused = if more.starts_with("hints") {
            advisory(w, Some(first), &["limits", more])
        } else {
            refused
        };
        let refused = refused.expect_err("above the cluster's");
        assert!(refused.contains("exceeds_cluster_ceiling"), "{refused}");
    }
    let after = advisory(w, Some(first), &["show"]).expect("shown");
    assert_eq!(before, after);
}

#[when(regex = r"^the first one's admin lets it have (\d+) workflows at a time$")]
async fn when_few(w: &mut KisekiWorld, workflows: u32) {
    let first = w.telemetry.0[0].id;
    let limit = format!("workflows={workflows}");
    advisory(w, Some(first), &["limits", &limit, "phases=1"]).expect("set");
}

#[then(regex = r"^a node begins no more than (\d+) of the first one's, and more of the second's$")]
async fn then_few(w: &mut KisekiWorld, workflows: usize) {
    let [first, second] = &w.telemetry.0[..] else {
        panic!("two tenants");
    };
    // The node has it once it refuses a second phase, which was set with it. The number of
    // workflows holds from the next second on.
    until("the node has the new limits", || {
        first.has_no_second_phase()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    // Each has one already.
    for (tenant, most) in [(first, workflows), (second, workflows + 2)] {
        for one in 2..=most {
            let begun = tenant.begins_or_not(w, 1).await;
            begun.unwrap_or_else(|why| panic!("number {one}: {why:?}"));
        }
    }
    let refused = first.begins_or_not(w, 1).await.expect_err("one more");
    assert_eq!(refused, Why::BudgetExceeded);
}

#[then("a cluster admin sets the cluster's and no tenant's, and a tenant's admin its own alone")]
async fn then_own_alone(w: &mut KisekiWorld) {
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    let of_tenant = certs.mint_tenant_admin_cert(&w.telemetry.0[0].id.to_string());
    let of_cluster = certs.mint_admin_cert("alice");
    for (cert, words) in [
        (
            &of_tenant,
            &["advisory", "state", "draining", "--cluster"][..],
        ),
        (&of_cluster, &["advisory", "state", "draining"]),
    ] {
        admin_with(w, cert, 0, words).expect_err("not theirs");
    }
    // More than any tenant takes by itself, so nobody else notices.
    advisory(w, None, &["limits", "phases=2000"]).expect("a cluster admin's");
    let first = w.telemetry.0[0].id;
    let got = advisory(w, Some(first), &["limits", "phases=2000"]);
    let shown = advisory(w, Some(first), &["show"]);
    // Before anything is judged: others use the cluster too.
    advisory(w, None, &["limits", "phases=default"]).expect("back again");
    got.expect("as much as the cluster gives now");
    assert_eq!(shown.expect("shown")["in_force"]["limits"]["phases"], 2000);
    let shown = advisory(w, Some(first), &["show"]).expect("shown");
    assert_eq!(shown["set"]["limits"]["phases"], 2000);
    assert_eq!(shown["in_force"]["limits"]["phases"], 1024);
}

#[then("a hint of the first one may ask for interactive priority, and that its object goes early")]
async fn then_asks(w: &mut KisekiWorld) {
    let first = &w.telemetry.0[0];
    let taken = first.wants(&first.workflow, pb::Priority::Interactive);
    taken.await.expect("nothing is set");
    first
        .is_early(&first.object(w).await)
        .await
        .expect("no hold");
}

#[when("the first one's admin allows no priority above batch, and only the profile batch-etl")]
async fn when_bounded(w: &mut KisekiWorld) {
    let first = w.telemetry.0[0].id;
    let words = ["allow", "priority=batch", "profiles=batch-etl"];
    advisory(w, Some(first), &words).expect("set");
    let holds = &advisory(w, Some(first), &["show"]).expect("shown")["in_force"];
    assert_eq!(holds["priority"], "batch");
    assert_eq!(holds["profiles"], serde_json::json!(["batch-etl"]));
}

#[then("the first one's workflow keeps its priority in this phase, and gets no other phase")]
async fn then_keeps(w: &mut KisekiWorld) {
    let first = &w.telemetry.0[0];
    until("no other phase begins", || async {
        let mut service = first.advisory.clone();
        let ask = pb::PhaseAdvanceRequest {
            correlation: Some(first.workflow.clone()),
            // Another one each time, because the node may take it before it knows.
            next_phase_id: 1 + u64::try_from(first.told().len()).expect("few"),
            next_phase_tag: String::new(),
        };
        let said = service.phase_advance(ask).await;
        match said.map_err(|e| e.to_string())?.into_inner().outcome {
            Some(pb::phase_advance_response::Outcome::Error(why))
                if why.code() == Why::ProfileRevoked =>
            {
                Ok(())
            }
            other => Err(format!("{other:?}")),
        }
    })
    .await;
    let still = first.wants(&first.workflow, pb::Priority::Interactive);
    still.await.expect("of the phase that began before");
}

#[then(
    "a node begins a workflow of the first one with that profile only, which asks for batch at most"
)]
async fn then_bounded(w: &mut KisekiWorld) {
    let first = &w.telemetry.0[0];
    let refused = first.begins_or_not(w, 1).await;
    assert_eq!(refused, Err(Why::ProfileNotAllowed));
    let mut ask = Tenant::declaration();
    ask.profile = pb::WorkloadProfile::BatchEtl.into();
    let made = first.advisory.clone().declare_workflow(ask).await;
    let Some(Declared::Success(made)) = made.expect("answered").into_inner().outcome else {
        panic!("the profile that is allowed is refused")
    };
    let made = super::telemetry::named(made.workflow_ref);
    let above = first.wants(&made, pb::Priority::Interactive).await;
    assert_eq!(above, Err(Why::PriorityNotAllowed));
    let taken = first.wants(&made, pb::Priority::Batch).await;
    taken.expect("the highest that is allowed");
    let wanted = [
        "SetAdvisoryBounds of the tenant, highest priority batch, profiles batch-etl: requested",
        "declare-workflow-rejected: ",
        "hint-rejected: ",
    ];
    first.has_on_record(w, &wanted).await;
}

#[then("the second one's asks for interactive priority as before")]
async fn then_second_asks(w: &mut KisekiWorld) {
    let second = &w.telemetry.0[1];
    second.begins_or_not(w, 1).await.expect("a new one begins");
    let taken = second.wants(&second.workflow, pb::Priority::Interactive);
    taken.await.expect("nothing is set for it");
}

#[when("a cluster admin sets a retention hold on the first one's bucket")]
async fn when_held(w: &mut KisekiWorld) {
    let first = &w.telemetry.0[0];
    let (name, bucket) = (first.bucket(), first.bucket());
    // Nothing else is in that bucket, so it disturbs nobody that the hold stays.
    let words = [
        "retention-hold",
        "set",
        &name,
        "bucket",
        &bucket,
        "--reason",
        "bdd",
    ];
    let certs = cluster(w).mtls_certs().expect("an mTLS cluster");
    admin_with(w, &certs.mint_admin_cert("ops-hold"), 0, &words).expect("held");
}

#[then("a hint of the first one cannot say any more that its object goes early")]
async fn then_held(w: &mut KisekiWorld) {
    let first = &w.telemetry.0[0];
    let refused = first.is_early(&first.object(w).await).await;
    assert_eq!(refused, Err(Why::RetentionPolicyConflict));
}

#[then("the second one's object is to the first one as none")]
async fn then_as_none(w: &mut KisekiWorld) {
    let [first, second] = &w.telemetry.0[..] else {
        panic!("two tenants");
    };
    let theirs = second.object(w).await;
    second
        .is_early(&theirs)
        .await
        .expect("its own, and no hold");
    let none = uuid::Uuid::new_v4().to_string();
    for of in [theirs, none] {
        assert_eq!(first.is_early(&of).await, Err(Why::ScopeNotFound));
    }
}
