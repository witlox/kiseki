//! ADR-059 D3, step 9: who shows a Kerberos ticket over NFS, by the realms and service keys in
//! this node's copy of the control plane. The gateway has the contexts, `kiseki-keymanager`
//! reads the tickets.

use std::collections::HashMap;
use std::fmt::{Display, Write as _};
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_common::rights::Requester;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_control::control_audit::ControlAuditAction;
use kiseki_control::idp::kerberos::Services;
use kiseki_control::idp::providers::Providers;
use kiseki_gateway::nfs_gss::{Shown, Signs, Ticket, Tickets};
use kiseki_gateway::nfs_pass::NoPass;
use kiseki_keymanager::kerberos::{self, Context, Etype, Key, Principal, ServiceKey};
use parking_lot::Mutex;
use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::access_keys::S3Keys;

/// Of how many tickets of a tenant it is remembered that their use is recorded.
const MAX_USED: usize = if cfg!(test) { 3 } else { 65_536 };
/// Anybody can show something that is refused.
const SAY_EVERY: Duration = Duration::from_secs(10);

/// The service keys of a tenant as tickets are opened with them.
#[derive(Default)]
pub(super) struct ServiceKeys {
    keys: Vec<ServiceKey>,
    /// The number of each, in their order.
    numbers: Vec<u64>,
}

impl ServiceKeys {
    pub(super) fn of(services: &Services) -> Self {
        let mut all = Self::default();
        for service in services.values() {
            let principal = Principal {
                realm: service.realm.clone(),
                name: service.name.split('/').map(str::to_owned).collect(),
            };
            for key in &service.keys {
                let bytes = |kind| Key::new(kind, &key.secret.0);
                // Only those that can be used were taken from the keytab.
                let Some(of) = Etype::of(key.kind.into()).and_then(bytes) else {
                    continue;
                };
                all.numbers.push(key.number);
                all.keys.push(ServiceKey {
                    service: principal.clone(),
                    version: key.version,
                    key: of,
                });
            }
        }
        all
    }
}

/// A ticket whose use is recorded, or is being recorded.
struct Used {
    until: u64,
    recorded: Arc<OnceCell<()>>,
}

/// A ticket by its digest, and the number of the key that opened it.
type Which = ([u8; 32], u64);

/// What is remembered of the tickets that were shown.
#[derive(Default)]
pub(super) struct Seen {
    used: Mutex<HashMap<OrgId, HashMap<Which, Used>>>,
    /// When each reason for a refusal was last in the log.
    said: Mutex<HashMap<String, Instant>>,
}

impl Seen {
    fn use_of(&self, tenant: OrgId, ticket: &Ticket, now: u64) -> Arc<OnceCell<()>> {
        let mut used = self.used.lock();
        let of = used.entry(tenant).or_default();
        let which = (ticket.digest, ticket.key);
        if let Some(used) = of.get(&which) {
            return Arc::clone(&used.recorded);
        }
        if of.len() >= MAX_USED {
            of.retain(|_, used| used.until > now);
        }
        if of.len() >= MAX_USED {
            // They are recorded once more.
            of.clear();
        }
        let recorded = Arc::default();
        of.insert(
            which,
            Used {
                until: ticket.until,
                recorded: Arc::clone(&recorded),
            },
        );
        recorded
    }

    /// Whether `why` is to be in the log now.
    fn says(&self, why: &str) -> bool {
        let mut said = self.said.lock();
        let is_new = said.get(why).is_none_or(|at| at.elapsed() >= SAY_EVERY);
        if is_new {
            said.insert(why.to_owned(), Instant::now());
        }
        is_new
    }
}

/// The context with a client.
struct With(Context);

impl Signs for With {
    fn sign(&self, text: &[u8]) -> Vec<u8> {
        self.0.sign(text)
    }

    fn is_signed(&self, text: &[u8], signature: &[u8]) -> bool {
        self.0.verify(text, signature)
    }

    fn seal(&self, text: &[u8]) -> Option<Vec<u8>> {
        self.0.seal(text).ok()
    }

    fn open(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        let mut text = self.0.open(sealed)?;
        Some(std::mem::take(&mut *text))
    }
}

impl S3Keys {
    /// Who the people of `tenant` are and what opens their tickets.
    async fn known(
        &self,
        tenant: OrgId,
    ) -> Result<Option<(Arc<Providers>, Arc<ServiceKeys>)>, NoPass> {
        // Nobody will ever be able to tell more than this.
        let keys = self.tenant_keys.tenant(tenant).await;
        if matches!(keys, Err(DeltaCodecError::TenantShredded)) {
            self.kept.forget(tenant);
            return Err(NoPass::Over);
        }
        let known = self.kept.with_service_keys(tenant).await;
        known.map_err(|_| NoPass::Unavailable)
    }

    /// The operator hears why, and not of whom (`I-Acc8`).
    fn refused(&self, tenant: OrgId, why: impl Display) -> NoPass {
        let why = why.to_string();
        if self.seen.says(&why) {
            tracing::info!(tenant = %tenant.0, why, "a Kerberos ticket was refused");
        }
        NoPass::Over
    }

    /// I-A7: that somebody uses `ticket` is recorded before anything is done for them, and once.
    async fn is_recorded(&self, tenant: OrgId, ticket: &Ticket, now: u64) -> Result<(), NoPass> {
        let recorded = self.seen.use_of(tenant, ticket, now);
        let record = || async {
            let mut id = String::with_capacity(32);
            for byte in &ticket.digest[..16] {
                let _ = write!(id, "{byte:02x}");
            }
            let action = ControlAuditAction::UseTicket {
                tenant,
                id,
                provider: ticket.who.issuer.clone(),
                service_key: ticket.key,
            };
            self.recorded(&action).await
        };
        // Whoever comes while it is being recorded waits for that. If it fails, the next one tries.
        let recorded = recorded.get_or_try_init(record).await;
        recorded.copied().map_err(|_| NoPass::Unavailable)
    }
}

#[tonic::async_trait]
impl Tickets for S3Keys {
    async fn accept(&self, tenant: OrgId, token: &[u8], now: u64) -> Result<Shown, NoPass> {
        let nothing = || self.refused(tenant, "the tenant has no realm");
        let (providers, services) = self.known(tenant).await?.ok_or_else(nothing)?;
        let shown = kerberos::accept(&services.keys, token, now);
        let shown = shown.map_err(|why| self.refused(tenant, why))?;
        let (realm, name) = (&shown.client.realm, shown.client.unqualified());
        let who = providers.vouched_by_ticket(realm, &name, shown.logged_in);
        let (who, epoch) = who.map_err(|why| self.refused(tenant, why))?;
        Ok(Shown {
            ticket: Ticket {
                who,
                key: services.numbers[shown.by],
                epoch,
                until: shown.until,
                digest: shown.ticket,
            },
            signs: Box::new(With(shown.context)),
            answer: shown.answer,
            shown: shown.shown,
            shown_until: shown.shown_until,
        })
    }

    async fn judge(&self, tenant: OrgId, ticket: &Ticket, now: u64) -> Result<Requester, NoPass> {
        let (providers, services) = self.known(tenant).await?.ok_or(NoPass::Over)?;
        let counts = now < ticket.until
            && services.numbers.contains(&ticket.key)
            && providers.is_still_of(&ticket.who.issuer, ticket.epoch);
        if !counts {
            return Err(NoPass::Over);
        }
        self.is_recorded(tenant, ticket, now).await?;
        Ok(Requester::identified(tenant, ticket.who.clone()))
    }

    async fn has_realm(&self, tenant: OrgId) -> Result<bool, NoPass> {
        let known = self.known(tenant).await?;
        let mut all = known.iter().flat_map(|(providers, _)| providers.all());
        Ok(all.any(|kept| kept.provider.naming.realm.is_some()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `I-Acc8`: the operator hears why, once in a while, and whoever shows many does not fill the log.
    #[tokio::test(start_paused = true)]
    async fn why_a_ticket_was_refused_is_said_now_and_then() {
        let seen = Seen::default();
        assert!(seen.says("one") && !seen.says("one") && seen.says("other"));
        tokio::time::advance(SAY_EVERY.saturating_sub(Duration::from_millis(1))).await;
        assert!(!seen.says("one"));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(seen.says("one") && !seen.says("one"));
    }
}
