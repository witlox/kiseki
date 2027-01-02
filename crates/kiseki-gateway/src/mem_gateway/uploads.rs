//! An upload in parts that another node began (GH #716, ADR-040 §D11).
//!
//! The node that a client talks to judges who asks and by what right, and stores the content of a
//! part. What the upload has so far is in the memory of the node that began it, and that node makes
//! the object. It is asked what is needed for that, and it asks nobody.

use std::sync::Arc;

use kiseki_common::ids::{ChunkId, ChunkRef, CompositionId, NamespaceId, NodeId, OrgId};
use kiseki_composition::composition::CompositionOps as _;
use kiseki_composition::naming::NameKey;
use kiseki_composition::rights::{RecordError, RightsNote, SealedRecord};
use kiseki_log::intent::PerspectiveSeq;

use super::{
    is_too_far_ahead, name_error, same_tenant, tenant_key_error, InMemoryGateway,
    MAX_PRESENTED_AHEAD_MS,
};
use crate::error::GatewayError;
use crate::ops::{GatewayOps as _, Upload};
use crate::upload_id;

/// An upload as one node names it to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenUpload {
    /// As its client has it.
    pub id: String,
    /// Whose bucket it is in.
    pub tenant: OrgId,
    /// That bucket.
    pub namespace: NamespaceId,
}

/// What the node that has an upload says of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookedAt {
    /// What the object is going to be called, and who began the upload:
    /// [`SealedRecord::of_upload`].
    pub about: SealedRecord,
    /// How long the part is now that was asked for. 0: there is none.
    pub part_length: u64,
}

/// A part whose content is stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPart {
    /// Its number.
    pub number: u32,
    /// Its content.
    pub chunk: ChunkRef,
    /// How long it is.
    pub length: u64,
}

/// How another node completes an upload for its client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completes {
    /// The parts that the client lists. `None`: every part.
    pub listed: Option<Vec<(u32, ChunkId)>>,
    /// What was judged: [`SealedRecord::of_note`]. `None`: the client has no right to it now.
    pub rights: Option<SealedRecord>,
    /// I-V5: higher than every write that the node or its client knows of.
    pub after: PerspectiveSeq,
}

/// The object of a completed upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Made {
    /// Its id.
    pub object: CompositionId,
    /// I-V5: not below the sequence of the write that made it.
    pub upto: PerspectiveSeq,
}

/// The uploads that other nodes have.
///
/// Every call is `NotFound` if that node has no such upload, or if the cluster does not have the
/// node any more; and `ServiceUnavailable` if the node does not answer.
#[async_trait::async_trait]
pub trait UploadsElsewhere: Send + Sync {
    /// [`InMemoryGateway::look_at_upload`] of `node`.
    async fn look(
        &self,
        node: NodeId,
        upload: &OpenUpload,
        part_number: u32,
    ) -> Result<LookedAt, GatewayError>;

    /// [`InMemoryGateway::add_part`] of `node`.
    async fn add_part(
        &self,
        node: NodeId,
        upload: &OpenUpload,
        part: NewPart,
    ) -> Result<(), GatewayError>;

    /// [`InMemoryGateway::complete_for`] of `node`.
    async fn complete(
        &self,
        node: NodeId,
        upload: &OpenUpload,
        how: Completes,
    ) -> Result<Option<Made>, GatewayError>;

    /// [`InMemoryGateway::abort_for`] of `node`.
    async fn abort(&self, node: NodeId, upload: &OpenUpload) -> Result<(), GatewayError>;
}

/// An upload that whoever asks may go on with.
pub(super) struct Found {
    /// What the node that has it calls it.
    pub(super) id: String,
    /// What the object is going to be called.
    pub(super) name: Option<String>,
    /// Where it is, if it is not here.
    pub(super) there: Option<There>,
}

/// At another node.
pub(super) struct There {
    node: NodeId,
    asked: OpenUpload,
    /// See [`LookedAt::part_length`].
    pub(super) part_length: u64,
    elsewhere: Arc<dyn UploadsElsewhere>,
}

/// The answer if there is none, or it is not for whoever asks: nobody is told which.
pub(super) fn no_such_upload(id: &str) -> GatewayError {
    GatewayError::NotFound(format!("multipart upload {id}"))
}

fn record_error(e: RecordError) -> GatewayError {
    match e {
        RecordError::Key(e) => tenant_key_error(e),
        RecordError::List(e) => GatewayError::Upstream(e.to_string()),
    }
}

/// What the store calls an upload is a UUID.
fn uuid_of(id: &str) -> Result<uuid::Uuid, GatewayError> {
    uuid::Uuid::parse_str(id).map_err(|_| no_such_upload(id))
}

impl There {
    /// The node that has the upload gets a part, whose content is stored.
    pub(super) async fn add_part(&self, part: NewPart) -> Result<(), GatewayError> {
        self.elsewhere.add_part(self.node, &self.asked, part).await
    }

    pub(super) async fn abort(&self) -> Result<(), GatewayError> {
        self.elsewhere.abort(self.node, &self.asked).await
    }
}

impl InMemoryGateway {
    /// Where the uploads are that other nodes have. Once, when the server starts.
    pub fn set_uploads_elsewhere(&self, elsewhere: Arc<dyn UploadsElsewhere>) {
        let _ = self.uploads_elsewhere.set(elsewhere);
    }

    /// The upload, wherever it is, if it is in that bucket, under that name, whoever asks began
    /// it, and the bucket is that tenant's (I-T1, ADR-058 D6, ADR-059 D6).
    pub(super) async fn find_upload(
        &self,
        upload: &Upload,
        part_number: u32,
    ) -> Result<Found, GatewayError> {
        let none = || no_such_upload(&upload.id);
        let (id, node) = upload_id::read(&upload.id).ok_or_else(none)?;
        if node == self.node_id {
            let name = self.own_upload(upload, id)?;
            return Ok(Found {
                id: id.to_owned(),
                name,
                there: None,
            });
        }
        let elsewhere = self.uploads_elsewhere.get().ok_or_else(none)?;
        let (tenant, namespace) = (upload.who.tenant(), upload.namespace_id);
        // I-T1: nobody is asked about a bucket that is not that tenant's. It may have been made at
        // another node just now.
        let theirs = || {
            let ns = self.compositions.namespace(namespace);
            ns.is_some_and(|ns| same_tenant(ns.tenant_id, tenant))
        };
        if !theirs() && (!self.await_floor_of_now(namespace).await? || !theirs()) {
            return Err(none());
        }
        let asked = OpenUpload {
            id: upload.id.clone(),
            tenant,
            namespace,
        };
        let looked = elsewhere.look(node, &asked, part_number).await?;
        let key = self.tenant_name_key(tenant).await?;
        let about = looked.about.open_upload(uuid_of(id)?, key.as_ref());
        let (name, by) = about.map_err(record_error)?;
        if upload.name.as_ref().is_some_and(|asked| *asked != name) {
            return Err(none());
        }
        crate::recording::saw(namespace, None);
        let who = upload.who.identity();
        if by != who.map(|who| (who.issuer.clone(), who.subject.clone())) {
            // They are told that it is not there.
            crate::recording::refused();
            return Err(none());
        }
        Ok(Found {
            id: id.to_owned(),
            name: Some(name),
            there: Some(There {
                node,
                asked,
                part_length: looked.part_length,
                elsewhere: Arc::clone(elsewhere),
            }),
        })
    }

    /// The node that has the upload makes the object, by the rights that were `judged` here.
    pub(super) async fn complete_there(
        &self,
        id: &str,
        there: &There,
        listed: Option<Vec<(u32, ChunkId)>>,
        judged: Result<RightsNote, GatewayError>,
    ) -> Result<CompositionId, GatewayError> {
        let (rights, refused) = match judged {
            Ok(rights) => {
                let key = self.tenant_name_key(there.asked.tenant).await?;
                let sealed = SealedRecord::of_note(uuid_of(id)?, &rights, key.as_ref());
                (Some(sealed.map_err(record_error)?), None)
            }
            // A completion that is in the log is answered by what it made. Whether there is one,
            // the other node knows.
            Err(refused) => (None, Some(refused)),
        };
        let how = Completes {
            listed,
            rights,
            after: self.next_perspective_seq(),
        };
        let made = there.elsewhere.complete(there.node, &there.asked, how);
        let made = made.await?.ok_or_else(|| {
            let odd = || GatewayError::Upstream("the upload's node wants a right it has".into());
            refused.unwrap_or_else(odd)
        })?;
        // The object is made, so nothing below is an error for the client. What this node
        // acknowledges from now on comes after it, and who asked here finds it here.
        if let Err(e) = self.observe_perspective(made.upto) {
            tracing::warn!(error = %e, node = there.node.0, "upload in parts: the clocks differ");
        }
        if let Err(e) = self.presented_read_floor(there.asked.namespace).await {
            tracing::warn!(error = %e, "upload in parts: its object is not here yet");
        }
        Ok(made.object)
    }

    /// What this node calls an upload that another node asks for, if it is open here in that
    /// bucket and the bucket is that tenant's (I-T1). Who of the tenant may go on with it, the
    /// other node judges.
    fn asked_upload<'a>(&self, asked: &'a OpenUpload) -> Result<&'a str, GatewayError> {
        let here = upload_id::read(&asked.id).filter(|(_, node)| *node == self.node_id);
        let (id, _) = here.ok_or_else(|| no_such_upload(&asked.id))?;
        if !self.is_open(id, asked.namespace, asked.tenant) {
            return Err(no_such_upload(&asked.id));
        }
        Ok(id)
    }

    /// What another node has to know of an upload of this one to judge a request about it.
    ///
    /// # Errors
    /// `NotFound`. `ServiceUnavailable`: the tenant's key cannot be had now.
    pub async fn look_at_upload(
        &self,
        asked: &OpenUpload,
        part_number: u32,
    ) -> Result<LookedAt, GatewayError> {
        let id = self.asked_upload(asked)?;
        let key = self.tenant_name_key(asked.tenant).await?;
        let begun = self.compositions.upload_begun(id);
        let (name, by) = begun.ok_or_else(|| no_such_upload(&asked.id))?;
        let about = SealedRecord::of_upload(uuid_of(id)?, &name, by.identity(), key.as_ref());
        Ok(LookedAt {
            about: about.map_err(record_error)?,
            part_length: self.compositions.part_len(id, part_number),
        })
    }

    /// Another node stored the content of a part: it is in the upload from now on.
    ///
    /// # Errors
    /// `NotFound`. `InvalidArgument`: no part is like that. `ServiceUnavailable`: the upload is
    /// being completed.
    pub fn add_part(&self, asked: &OpenUpload, part: NewPart) -> Result<(), GatewayError> {
        let id = self.asked_upload(asked)?;
        super::is_a_part(part.number, part.length)?;
        self.put_part(id, part)
    }

    /// The part is in the upload `id` of this node, in place of one with its number.
    pub(super) fn put_part(&self, id: &str, part: NewPart) -> Result<(), GatewayError> {
        self.compositions
            .upload_part(id, part.number, part.chunk, part.length)
            // It may have ended while the part was stored.
            .map_err(|e| name_error(&e))
    }

    /// Complete an upload of this node for another one. `None`: no object is made, because that
    /// needs a right and there is none.
    ///
    /// # Errors
    /// As [`crate::GatewayOps::complete_parts`].
    pub async fn complete_for(
        &self,
        asked: &OpenUpload,
        how: Completes,
    ) -> Result<Option<Made>, GatewayError> {
        let id = self.asked_upload(asked)?;
        // I-V5. Nothing is made if one of the two could not go by the other's sequence.
        self.observe_perspective(how.after)?;
        let theirs = how.after.0.physical_ms;
        if is_too_far_ahead(self.ingress_ms(), theirs, MAX_PRESENTED_AHEAD_MS) {
            return Err(GatewayError::ServiceUnavailable(
                "the clocks of two nodes differ too much".into(),
            ));
        }
        let judged = match &how.rights {
            Some(sealed) => {
                let key: Arc<dyn NameKey> = self.tenant_name_key(asked.tenant).await?;
                let note = sealed.open_note(uuid_of(id)?, key.as_ref());
                Ok(note.map_err(record_error)?)
            }
            None => Err(GatewayError::AccessDenied),
        };
        let place = (asked.namespace, asked.tenant);
        let made = self.complete_here(id, place, how.listed, std::future::ready(judged));
        match made.await {
            Err(GatewayError::AccessDenied) if how.rights.is_none() => Ok(None),
            Err(e) => Err(e),
            Ok(object) => Ok(Some(Made {
                object,
                upto: self.next_perspective_seq(),
            })),
        }
    }

    /// End an upload of this node for another one.
    ///
    /// # Errors
    /// As [`crate::GatewayOps::abort_multipart`].
    pub async fn abort_for(&self, asked: &OpenUpload) -> Result<(), GatewayError> {
        let id = self.asked_upload(asked)?;
        self.abort_here(id).await
    }
}
