//! A tenant's records for its admin (`I-A2`): out of the audit log, with the identities
//! opened.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiseki_audit::operations::group::{Asked, Link};
use kiseki_audit::operations::read::{read, Part, Question};
use kiseki_audit::operations::ship::Objects;
use kiseki_audit::operations::Record;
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
use tokio_stream::StreamExt as _;
use tonic::Status;
use uuid::Uuid;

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

/// The tenants whose records are being read.
#[derive(Clone, Default)]
pub struct Readers(Arc<Mutex<BTreeSet<Uuid>>>);

/// The place of one of them, until this is dropped.
struct Reader(Readers, OrgId);

impl Readers {
    fn begin(&self, tenant: OrgId) -> Result<Reader, Status> {
        let mut now = self.0.lock().lock_or_die("reading.readers");
        if now.contains(&tenant.0) {
            let why = "the tenant's records are being read already at this node";
            return Err(Status::resource_exhausted(why));
        }
        if now.len() >= AT_ONCE {
            let why = "too many read records at this node: try again later";
            return Err(Status::resource_exhausted(why));
        }
        now.insert(tenant.0);
        Ok(Reader(self.clone(), tenant))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let Self(Readers(all), tenant) = self;
        all.lock().lock_or_die("reading.readers").remove(&tenant.0);
    }
}

#[tonic::async_trait]
impl<L: Link + Clone, O: Objects> RecordsReader for Reading<L, O> {
    async fn read(&self, tenant: OrgId, from_ms: u64, to_ms: u64) -> Result<Parts, Status> {
        let reader = self.readers.begin(tenant)?;
        let (way, segments) = (self.way.clone(), Arc::clone(&self.segments));
        let keys = Arc::clone(&self.keys);
        let (found, parts) = mpsc::channel(1);
        let (to, answer) = mpsc::channel(AHEAD);
        let (done, ended) = oneshot::channel();
        tokio::spawn(async move {
            let question = Question {
                tenant,
                from_ms,
                to_ms,
            };
            let look = async move {
                let looked = read(&way, &*segments, question, &found).await;
                looked.map_err(|e| Status::unavailable(e.to_string()))
            };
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
        Ok(Box::pin(answer.chain(end)))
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
        let taken = tokio::time::timeout(PATIENCE, to.send(told(part, keys.as_deref()))).await;
        let why = "nobody took the records for a minute";
        let taken = taken.map_err(|_| Status::deadline_exceeded(why))?;
        taken.map_err(|_| Status::cancelled("nobody takes the records"))?;
    }
    Ok(())
}

fn told(part: Part, keys: Option<&TenantKeyMaterial>) -> pb::OperationRecordsPart {
    let part = match part {
        Part::Node {
            node,
            complete_to_ms,
            lost,
            missing_ms,
            removed_before_ms,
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
        } => part::Part::Unreadable(part::Unreadable {
            first_ms,
            last_ms,
            records,
            why,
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
        bytes: record.bytes,
    }
}

#[cfg(test)]
mod tests;
