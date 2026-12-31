//! A tenant's records for its admin (`I-A2`): out of the audit log, with the identities
//! opened.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiseki_audit::operations::events::answer;
use kiseki_audit::operations::fetch::{Fetched, NoAnswer};
use kiseki_audit::operations::group::{Asked, Link};
use kiseki_audit::operations::read::{read, Part, Question};
use kiseki_audit::operations::ship::Objects;
use kiseki_audit::operations::{Operation, Record};
use kiseki_common::ids::OrgId;
use kiseki_common::locks::LockOrDie as _;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_control::operation_records::{Parts, RecordsReader};
use kiseki_gateway::recording::{opened, NO_KEY};
use kiseki_gateway::tenant_key_cache::{TenantKeyCache, TenantKeyMaterial};
use kiseki_proto::v1 as pb;
use pb::operation_record::Identity;
use pb::operation_records_part as part;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_stream::StreamExt as _;
use tonic::Status;
use uuid::Uuid;

use super::running::now_ms;

/// Over the audit group at the end of `way`.
pub struct Reading<L, O> {
    /// The way to the group's leader.
    pub way: Asked<L>,
    /// Where segments are.
    pub segments: Arc<O>,
    /// The tenants' keys.
    pub keys: Arc<TenantKeyCache>,
    /// Who reads now.
    pub readers: Readers,
}

/// So many parts wait for the one who reads.
const AHEAD: usize = 2;

/// So many read at a time at a node: a segment is unpacked as a whole.
const AT_ONCE: usize = 4;

/// Who takes nothing for so long gives their place to others.
const PATIENCE: Duration = Duration::from_secs(60);

/// So many receivers of a pipeline read beside them: they come back every minute, and nobody who
/// reads now and then takes their places, or gives them their own.
const RECEIVERS: usize = 2;

/// So long whoever had such a place lets others go first who were refused one.
const TURN: Duration = Duration::from_secs(60);
/// How long one that was refused counts as waiting. It comes back after a minute, and a little.
const WAITS: Duration = Duration::from_secs(180);

/// The tenants whose records are being read, each by its admin or by the receiver of its pipeline.
#[derive(Clone, Default)]
pub struct Readers(Arc<Mutex<Places>>);

#[derive(Default)]
struct Places {
    taken: BTreeSet<(Uuid, Who)>,
    /// The receivers that had one a moment ago, and until when.
    had: BTreeMap<Uuid, Instant>,
    /// Those that were refused because there was none, and when.
    refused: BTreeMap<Uuid, Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Who {
    Admin,
    Receiver,
}

/// The place of one of them, until this is dropped.
struct Reader(Readers, (Uuid, Who));

impl Readers {
    fn begin(&self, tenant: OrgId, who: Who) -> Result<Reader, Status> {
        let mut now = self.0.lock().lock_or_die("reading.readers");
        let place = (tenant.0, who);
        if now.taken.contains(&place) {
            let why = "the tenant's records are being read already at this node";
            return Err(Status::resource_exhausted(why));
        }
        now.had.retain(|_, at| at.elapsed() < TURN);
        now.refused.retain(|_, at| at.elapsed() < WAITS);
        let others_wait = now.refused.keys().any(|other| *other != tenant.0);
        let had_a_turn = now.had.contains_key(&tenant.0) && others_wait;
        let taken = now.taken.iter().filter(|(_, other)| *other == who).count();
        let is_full = match who {
            Who::Admin => taken >= AT_ONCE,
            Who::Receiver => taken >= RECEIVERS,
        };
        if who == Who::Receiver && is_full {
            now.refused.insert(tenant.0, Instant::now());
        }
        if is_full || (who == Who::Receiver && had_a_turn) {
            let why = "too many read records at this node: try again later";
            return Err(Status::resource_exhausted(why));
        }
        if who == Who::Receiver {
            now.refused.remove(&tenant.0);
        }
        now.taken.insert(place);
        Ok(Reader(self.clone(), place))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let Self(Readers(all), place) = self;
        let mut now = all.lock().lock_or_die("reading.readers");
        now.taken.remove(place);
        if place.1 == Who::Receiver {
            now.had.insert(place.0, Instant::now());
        }
    }
}

#[tonic::async_trait]
impl<L: Link + Clone, O: Objects> RecordsReader for Reading<L, O> {
    async fn read(&self, tenant: OrgId, from_ms: u64, to_ms: u64) -> Result<Parts, Status> {
        let reader = self.readers.begin(tenant, Who::Admin)?;
        let (way, segments) = (self.way.clone(), Arc::clone(&self.segments));
        let question = Question {
            tenant,
            from_ms,
            to_ms,
        };
        let (found, parts) = mpsc::channel(1);
        let look = async move {
            let looked = read(&way, &*segments, question, &found).await;
            looked.map_err(|e| Status::unavailable(e.to_string()))
        };
        Ok(self.answer(tenant, reader, look, parts))
    }

    async fn fetch(&self, tenant: OrgId, with_events: bool) -> Result<Parts, Status> {
        let reader = self.readers.begin(tenant, Who::Receiver)?;
        let (way, segments) = (self.way.clone(), Arc::clone(&self.segments));
        let (found, parts) = mpsc::channel(1);
        let look = async move {
            let looked = answer(&way, &*segments, tenant, with_events, now_ms(), &found);
            looked.await.map_err(|e| match e {
                NoAnswer::NoPipeline => Status::failed_precondition(e.to_string()),
                NoAnswer::NotNow(_) => Status::unavailable(e.to_string()),
            })
        };
        Ok(self.answer(tenant, reader, look, parts))
    }
}

impl<L, O> Reading<L, O> {
    /// What `look` finds, with the identities opened.
    fn answer(
        &self,
        tenant: OrgId,
        reader: Reader,
        look: impl Future<Output = Result<(), Status>> + Send + 'static,
        parts: mpsc::Receiver<Part>,
    ) -> Parts {
        let keys = Arc::clone(&self.keys);
        let (to, answer) = mpsc::channel(AHEAD);
        let (done, ended) = oneshot::channel();
        tokio::spawn(async move {
            let both = tokio::try_join!(look, pass_on(tenant, &keys, parts, to));
            drop(reader);
            let _ = done.send(both.map(|_| ()));
        });
        let answer = tokio_stream::wrappers::ReceiverStream::new(answer).map(Ok);
        // An answer that stops in the middle must not look like a complete one.
        let end = futures::stream::once(ended).filter_map(|ended| match ended {
            Ok(Ok(())) => None,
            Ok(Err(why)) => Some(Err(why)),
            Err(_) => Some(Err(Status::internal("the answer broke off"))),
        });
        Box::pin(answer.chain(end))
    }
}

/// Open the identities in `parts` and give them on.
async fn pass_on(
    tenant: OrgId,
    keys: &TenantKeyCache,
    mut parts: mpsc::Receiver<Part>,
    to: mpsc::Sender<pb::OperationRecordsPart>,
) -> Result<(), Status> {
    while let Some(part) = parts.recv().await {
        let part = match part {
            // No key opens anything in them, so they are there without one.
            events @ (Part::Events { .. } | Part::Told(_) | Part::ToldTo { .. }) => {
                taken(told(events, None), &to).await?;
                continue;
            }
            part => part,
        };
        // For each part: nothing is opened with a key for longer than the cache keeps it
        // (`I-K15`), however long the reading takes.
        let keys = match keys.tenant(tenant).await {
            Ok(keys) => Some(keys),
            // The records outlive the keys, and who it was does not (`I-Acc8`).
            Err(DeltaCodecError::TenantShredded) => None,
            Err(error) => {
                return Err(Status::unavailable(format!(
                    "the tenant's keys are not to be had: {error}"
                )))
            }
        };
        taken(told(part, keys.as_deref()), &to).await?;
    }
    Ok(())
}

async fn taken(
    part: pb::OperationRecordsPart,
    to: &mpsc::Sender<pb::OperationRecordsPart>,
) -> Result<(), Status> {
    let taken = tokio::time::timeout(PATIENCE, to.send(part)).await;
    let why = "nobody took the records for a minute";
    let taken = taken.map_err(|_| Status::deadline_exceeded(why))?;
    taken.map_err(|_| Status::cancelled("nobody takes the records"))
}

fn told(part: Part, keys: Option<&TenantKeyMaterial>) -> pb::OperationRecordsPart {
    let part = match part {
        Part::Node {
            node,
            complete_to_ms,
            lost,
            missing_ms,
            removed_before_ms,
            confirmed_ms,
        } => {
            let gap = |(from_ms, to_ms), records| part::Gap {
                from_ms,
                to_ms,
                records,
            };
            let lost = lost
                .into_iter()
                .map(|(from, to, n)| gap((from, to), Some(n)));
            let missing = missing_ms.into_iter().map(|during| gap(during, None));
            part::Part::Node(part::Node {
                node_id: node.0,
                complete_to_ms,
                gaps: lost.chain(missing).collect(),
                removed_before_ms,
                confirmed_ms,
            })
        }
        Part::Records(records) => {
            let records = records.iter().map(|r| record(r, keys));
            part::Part::Records(part::Records {
                records: records.collect(),
            })
        }
        Part::Unreadable {
            ended_ms: (first_ms, last_ms),
            records,
            why,
            segment,
            given_up,
        } => part::Part::Unreadable(part::Unreadable {
            first_ms,
            last_ms,
            records,
            why,
            segment: segment.0.to_string(),
            given_up,
        }),
        Part::Fetched(Fetched { generation, up_to }) => part::Part::Fetched(pb::RecordsFetched {
            pipeline: generation,
            node_id: up_to.node.0,
            to_ms: up_to.to_ms,
            late: up_to.late,
        }),
        Part::More => part::Part::More(part::More {}),
        Part::Events {
            confirmed,
            first,
            removed_before_ms,
        } => part::Part::Events(part::Events {
            confirmed,
            first,
            removed_before_ms,
        }),
        Part::Told(events) => {
            let events = events.into_iter().map(|event| part::Event {
                sequence: event.sequence,
                at_ms: event.at_ms,
                r#type: event.kind,
                actor: event.actor,
                text: event.description,
            });
            part::Part::Told(part::Told {
                events: events.collect(),
            })
        }
        Part::ToldTo { generation, last } => part::Part::EventsFetched(pb::EventsFetched {
            pipeline: generation,
            last,
        }),
    };
    pb::OperationRecordsPart { part: Some(part) }
}

fn record(record: &Record, keys: Option<&TenantKeyMaterial>) -> pb::OperationRecord {
    let sealed = record.who.identity.as_deref();
    let identity = sealed.filter(|text| *text != NO_KEY);
    let identity = identity
        .zip(keys)
        .and_then(|(text, keys)| opened(keys, text));
    let identity = identity.map(|(issuer, subject)| Identity { issuer, subject });
    let value = |id: uuid::Uuid| id.to_string();
    let hints = record.operation == Operation::Hint;
    let refusals = record.outcome == kiseki_audit::operations::Outcome::OverQuota;
    pb::OperationRecord {
        sequence: record.sequence,
        at_ms: record.at_ms,
        surface: record.surface.name().to_owned(),
        operation: record.operation.name().to_owned(),
        outcome: record.outcome.name().to_owned(),
        begun: record.begun,
        principal: record.who.principal.to_string(),
        identity_sealed: sealed.is_some() && identity.is_none(),
        identity,
        namespace_id: record
            .namespace
            .map(|ns| pb::NamespaceId { value: value(ns.0) }),
        object: record
            .object
            .map(|id| pb::CompositionId { value: value(id.0) }),
        workflow_ref: record.workflow.map(value).unwrap_or_default(),
        bytes: if hints || refusals { 0 } else { record.bytes },
        hints: if hints { record.bytes } else { 0 },
        refusals: if refusals { record.bytes } else { 0 },
        fencing_token: record.token,
    }
}

#[cfg(test)]
mod tests;
