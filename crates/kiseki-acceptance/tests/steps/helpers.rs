#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Shared test helpers for step definitions.
//! Utility functions used across multiple step files.

/// Assert that the production code under test emitted an audit event of
/// `event_type` into the World's shared audit log.
///
/// This is the helper `specs/fidelity/INDEX.md` §5 asks for, and the point
/// of it is the direction of data flow: the step **queries** the log, it
/// does not write to it. The anti-pattern this replaces was a `Then` body
/// that did `world.audit_log.append(AuditEvent{…})` itself and then
/// asserted the log was non-empty — a step that passes whether or not any
/// production path ever emits.
///
/// No before/after snapshot is needed: cucumber builds a fresh `World` per
/// scenario, so the log starts empty and any matching event necessarily
/// arrived during this scenario. `from: SequenceNumber(1)` is the first
/// sequence an append can occupy.
///
/// `tenant_id: None` queries across tenants — pass a tenant explicitly via
/// [`assert_audit_event_for_tenant`] when the scenario is about isolation.
pub fn assert_audit_event_emitted(
    log: &std::sync::Arc<kiseki_audit::store::AuditLog>,
    event_type: kiseki_audit::event::AuditEventType,
    what_should_have_emitted: &str,
) {
    assert_audit_event_for_tenant(log, event_type, None, what_should_have_emitted);
}

/// As [`assert_audit_event_emitted`], scoped to one tenant — for scenarios
/// whose claim is that the event is attributed to the right tenant.
pub fn assert_audit_event_for_tenant(
    log: &std::sync::Arc<kiseki_audit::store::AuditLog>,
    event_type: kiseki_audit::event::AuditEventType,
    tenant_id: Option<kiseki_common::ids::OrgId>,
    what_should_have_emitted: &str,
) {
    use kiseki_audit::store::{AuditOps, AuditQuery};
    let wanted = format!("{event_type:?}");
    let events = log.query(&AuditQuery {
        tenant_id,
        from: kiseki_common::ids::SequenceNumber(1),
        limit: 256,
        event_type: Some(event_type),
    });
    assert!(
        !events.is_empty(),
        "no {wanted} audit event was emitted — {what_should_have_emitted} \
         must emit one. This step queries the audit log; it does not write to \
         it, so an empty log means the production path emitted nothing.",
    );
}

/// The id in the answer to a `CreateMultipartUpload`: a UUID, so nothing in it
/// is escaped.
pub fn upload_id_in(answer: &str) -> String {
    let id = answer.split_once("<UploadId>").and_then(|(_, rest)| {
        let (id, _) = rest.split_once("</UploadId>")?;
        Some(id.to_owned())
    });
    id.unwrap_or_else(|| panic!("no upload id in {answer}"))
}

/// The body of a `CompleteMultipartUpload` with these parts: number and `ETag`.
pub fn part_list(parts: &std::collections::BTreeMap<usize, String>) -> String {
    let part = |(number, etag): (&usize, &String)| {
        format!("<Part><PartNumber>{number}</PartNumber><ETag>{etag}</ETag></Part>")
    };
    let parts: String = parts.iter().map(part).collect();
    format!("<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>")
}

/// The keys of an S3 listing, in its order.
pub(crate) fn listed_keys(xml: &str) -> Vec<String> {
    let after = xml.split("<Key>").skip(1);
    let key = |rest: &str| rest.split_once("</Key>").expect("a key's end").0.to_owned();
    after.map(key).collect()
}
