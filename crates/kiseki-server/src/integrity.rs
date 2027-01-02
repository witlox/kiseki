//! Tells when somebody may get at the keys in this server's memory (I-O7, ADR-018): in the log,
//! in `kiseki_memory_exposed`, in the cluster's audit log, and in that of each tenant whose key
//! the server holds at that moment. It goes on serving.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use kiseki_audit::event::{AuditEvent, AuditEventType};
use kiseki_audit::{audit_text, AuditOps, AuditText};
use kiseki_common::ids::OrgId;
use kiseki_common::profile::Profile;
use kiseki_crypto::onlookers::{shut_out, watch, Sign, Told};
use prometheus::{IntGaugeVec, Opts};

fn gauge() -> &'static IntGaugeVec {
    static G: OnceLock<IntGaugeVec> = OnceLock::new();
    G.get_or_init(|| {
        let about = Opts::new(
            "kiseki_memory_exposed",
            "1 while somebody may get at the keys in this server's memory, by sign",
        );
        prometheus::register_int_gauge_vec!(about, &["sign"]).expect("metric")
    })
}

/// Shuts other programs out. Not under the `dev` profile, where a debugger is welcome: then
/// nothing is watched either. If it fails, the watch says so.
pub fn begin(profile: Profile) {
    if profile == Profile::Dev {
        return;
    }
    let _ = shut_out();
}

/// The tenants whose keys are in memory now.
pub type Residents = Arc<dyn Fn() -> Vec<OrgId> + Send + Sync>;

/// Whom to tell, and of whom.
pub struct Watch {
    pub node: u64,
    pub audit: Arc<dyn AuditOps + Send + Sync>,
    pub residents: Residents,
}

/// Records that are not in the audit log yet. One that comes again takes the place of the first.
type Owed = BTreeMap<(Option<uuid::Uuid>, Sign), AuditEvent>;

/// What has been told to the cluster (`None`) and to each tenant. A tenant whose key comes into
/// memory later is told then of what is still there.
type ToldTo = BTreeMap<Option<uuid::Uuid>, Told>;

impl Watch {
    /// Looks every second, for ever.
    pub fn start(self, profile: Profile) {
        if profile == Profile::Dev {
            return;
        }
        let (seen, mut looks) = tokio::sync::mpsc::unbounded_channel();
        if let Err(e) = watch(move |now, there| seen.send((now, there)).is_ok()) {
            tracing::error!(error = %e, "nobody watches who reads this server's memory (I-O7)");
            return;
        }
        tokio::spawn(async move {
            let (mut told, mut owed) = (ToldTo::new(), Owed::new());
            while let Some((now, there)) = looks.recv().await {
                self.look(now, &there, &mut told, &mut owed);
                // What was seen while the last record was on its way goes first: it may be over.
                if looks.is_empty() {
                    self.pay(&mut owed).await;
                }
            }
        });
    }

    fn look(&self, now: Instant, there: &BTreeSet<Sign>, told: &mut ToldTo, owed: &mut Owed) {
        for sign in Sign::ALL {
            let is = i64::from(there.contains(&sign));
            gauge().with_label_values(&[sign.label()]).set(is);
        }
        for sign in told.entry(None).or_default().news(now, there) {
            tracing::error!(sign = sign.label(), "{} (I-O7)", sign.text());
            let of_node = audit_text!["storage node ", self.node, ": ", sign.text(), " (I-O7)"];
            owed.insert((None, sign), self.event(None, of_node));
        }
        if there.is_empty() && told.len() == 1 {
            return;
        }
        // Which node it is says nothing to a tenant, and is not theirs to know.
        for tenant in (self.residents)() {
            let news = told.entry(Some(tenant.0)).or_default().news(now, there);
            for sign in news {
                let what = audit_text![
                    "a storage node that holds your key: ",
                    sign.text(),
                    " (I-O7)"
                ];
                owed.insert((Some(tenant.0), sign), self.event(Some(tenant), what));
            }
        }
    }

    fn event(&self, tenant_id: Option<OrgId>, description: AuditText) -> AuditEvent {
        AuditEvent {
            event_type: AuditEventType::SecurityDowngradeEnabled,
            tenant_id,
            // When it was seen, which may be long before it can be recorded.
            timestamp: kiseki_audit::store::stamped_now(),
            ..crate::drain_driver::node_lifecycle_event(self.node, "kiseki-server", description)
        }
    }

    /// What cannot be recorded now is tried again at the next look.
    async fn pay(&self, owed: &mut Owed) {
        while let Some(next) = owed.first_entry() {
            if let Err(e) = self.audit.append_committed(next.get().clone()).await {
                tracing::error!(error = %e, left = owed.len(), "I-O7: not in the audit log yet");
                return;
            }
            next.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_audit::store::{AuditLog, AuditQuery};
    use kiseki_audit::testing::RefusingAudit;

    fn watch(audit: Arc<dyn AuditOps + Send + Sync>, holds: Vec<OrgId>) -> Watch {
        Watch {
            node: 7,
            audit,
            residents: Arc::new(move || holds.clone()),
        }
    }

    fn said(log: &AuditLog, tenant_id: Option<OrgId>) -> Vec<String> {
        let asked = AuditQuery {
            tenant_id,
            from: kiseki_common::ids::SequenceNumber(0),
            limit: 100,
            event_type: None,
        };
        let found = log.query(&asked).into_iter();
        found.map(|e| e.description.to_string()).collect()
    }

    /// The cluster's administrators learn which node it is; a tenant learns it only if its key is
    /// there, and not which node.
    #[tokio::test]
    async fn a_debugger_is_told_to_those_whose_keys_are_there() {
        let log = Arc::new(AuditLog::new());
        let [here, elsewhere] = [1, 2].map(|n| OrgId(uuid::Uuid::from_u128(n)));
        let watch = watch(Arc::clone(&log) as _, vec![here]);
        let (mut told, mut owed) = (ToldTo::new(), Owed::new());
        let debugger = BTreeSet::from([Sign::Debugger]);
        for _ in 0..3 {
            let now = Instant::now();
            watch.look(now, &debugger, &mut told, &mut owed);
            watch.pay(&mut owed).await;
        }
        let what = "a debugger is attached to the process, and can read the keys in it (I-O7)";
        assert_eq!(said(&log, None), [format!("storage node 7: {what}")]);
        let of_one = format!("a storage node that holds your key: {what}");
        assert_eq!(said(&log, Some(here)), [of_one]);
        assert_eq!(said(&log, Some(elsewhere)), [""; 0]);
        let shown = gauge().with_label_values(&["debugger"]).get();
        assert_eq!(shown, 1);
        let none = BTreeSet::new();
        watch.look(Instant::now(), &none, &mut told, &mut owed);
        assert_eq!(gauge().with_label_values(&["debugger"]).get(), 0);
    }

    /// Without a quorum the record waits, also when the debugger has left meanwhile.
    #[tokio::test]
    async fn what_was_not_recorded_is_recorded_later() {
        let here = OrgId(uuid::Uuid::from_u128(1));
        let (mut told, mut owed) = (ToldTo::new(), Owed::new());
        let refusing = watch(Arc::new(RefusingAudit), vec![here]);
        let readable = BTreeSet::from([Sign::Readable]);
        refusing.look(Instant::now(), &readable, &mut told, &mut owed);
        refusing.pay(&mut owed).await;
        assert_eq!(owed.len(), 2);
        let log = Arc::new(AuditLog::new());
        let again = watch(Arc::clone(&log) as _, vec![]);
        again.look(Instant::now(), &BTreeSet::new(), &mut told, &mut owed);
        again.pay(&mut owed).await;
        assert!(owed.is_empty());
        assert_eq!(said(&log, None).len(), 1);
        assert_eq!(said(&log, Some(here)).len(), 1);
    }
    /// A library from outside is there from the start on, when no tenant has a key in memory.
    #[tokio::test]
    async fn a_tenant_whose_key_comes_later_is_told_of_what_is_still_there() {
        let log = Arc::new(AuditLog::new());
        let here = OrgId(uuid::Uuid::from_u128(1));
        let (mut told, mut owed) = (ToldTo::new(), Owed::new());
        let preloaded = BTreeSet::from([Sign::Preloaded]);
        for holds in [vec![], vec![here], vec![], vec![here]] {
            let watch = watch(Arc::clone(&log) as _, holds);
            watch.look(Instant::now(), &preloaded, &mut told, &mut owed);
            watch.pay(&mut owed).await;
        }
        assert_eq!(said(&log, None).len(), 1);
        assert_eq!(said(&log, Some(here)).len(), 1);
    }
}
