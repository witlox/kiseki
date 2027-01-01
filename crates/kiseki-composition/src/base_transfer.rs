//! ADR-040 §D6.2 shard base transfer (GH #370).
//!
//! Once the log is pruned below a boundary `b`, a replica that lost its
//! composition store cannot rebuild it from deltas. Its hydrator halts on
//! the gap; this module lets it pull the shard base `(κ_p, p)`, `p ≥ b`,
//! from a caught-up voter and install it atomically with its
//! `last_applied_seq` (owner decision D1, 2026-12-16).
//!
//! - **Donor** ([`BaseExportService`]): exports the base once per pull,
//!   from one consistent read, and serves it in pages. A donor whose own
//!   hydrator for the shard is halted refuses.
//! - **Receiver** ([`pull_shard_base`]): tries each peer in turn, collects
//!   every page, and returns the base. The hydrator decides whether to
//!   install it.
//!
//! Records travel as the store's own encoded bytes, so a wrapped object
//! secret inside a composition stays opaque (ADR-003 Rev 2), and names
//! travel as tokens and sealed bytes (I-L7). The transport
//! is the Raft aux channel (`kiseki_log::intent_sync::SHARD_BASE_PAGE_TAG`),
//! which carries these bytes without reading them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, SequenceNumber, ShardId};
use kiseki_common::HybridLogicalClock;
use kiseki_log::intent::PerspectiveSeq;
use serde::{Deserialize, Serialize};

use crate::composition::{
    decode_namespace_create_payload, encode_namespace_create_payload, CompositionStore,
};
use crate::naming::{NameToken, SealedName};
use crate::persistent::encoding::{decode_composition, encode_composition};
use crate::persistent::{GivenPart, ShardBase};
use crate::rights::JudgedBy;

/// Version of the messages below. 7 = a row says since when it is over; 6 = with what the removals of
/// directories were judged by. A donor refuses a
/// request of any other version, so no page of another format is ever
/// decoded.
pub const TRANSFER_VERSION: u8 = 7;

/// Compositions per page. A page stays far below the aux frame limit.
pub const PAGE_ROWS: usize = 256;

/// How long a donor keeps an exported base for the pages that follow.
pub const SESSION_TTL: Duration = Duration::from_secs(120);

/// Pulls a shard base that ends at the given position or later for the
/// hydrator (ADR-040 §D6.2). `Err` is a reason for the log; the hydrator
/// stays halted and retries later.
pub type BaseFetchFn = Arc<
    dyn Fn(ShardId, SequenceNumber) -> BoxFuture<'static, Result<ShardBase, String>> + Send + Sync,
>;

/// A page request. `session = 0` starts a pull: the donor exports the base
/// and answers with page 0 and the session for the rest.
#[derive(Debug, Serialize, Deserialize)]
pub struct PageRequest {
    /// [`TRANSFER_VERSION`] of the receiver.
    pub version: u8,
    /// The donor's session, or 0 to start one.
    pub session: u64,
    /// Page index.
    pub page: u32,
}

/// A page, or the donor's reason for not serving.
#[derive(Debug, Serialize, Deserialize)]
pub enum PageResponse {
    /// One page of the base.
    Page {
        /// Session to quote for the remaining pages.
        session: u64,
        /// `p`: the position the whole base reflects.
        last_applied: u64,
        /// Number of pages in the base.
        pages: u32,
        /// Encoded composition records.
        comps: Vec<serde_bytes::ByteBuf>,
        /// The name binding of each record that has one.
        names: Vec<WireName>,
        /// The key check of each namespace named in the base; on page 0.
        name_checks: Vec<([u8; 16], [u8; 32])>,
        /// The namespaces the shard's log recorded, encoded as in their
        /// deltas; on page 0.
        namespaces: Vec<serde_bytes::ByteBuf>,
        /// The parts that the shard gave away (ADR-033 §3a); on page 0.
        given: Vec<GivenPart>,
        /// See `ShardBase::gone`; on page 0.
        gone: JudgedBy,
    },
    /// The donor cannot serve this base.
    Refused(String),
}

/// A name binding on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireName {
    ns: [u8; 16],
    token: [u8; 32],
    #[serde(with = "serde_bytes")]
    sealed: Vec<u8>,
    id: [u8; 16],
    file: [u8; 16],
    seq: Option<(u64, u32, u64)>,
}

impl WireName {
    fn from_base(n: &crate::persistent::BaseName) -> Self {
        let (ns, name, id, file, seq) = n;
        Self {
            ns: *ns.0.as_bytes(),
            token: name.token.0,
            sealed: name.sealed.clone(),
            id: *id.0.as_bytes(),
            file: *file.0.as_bytes(),
            seq: seq.map(|s| (s.0.physical_ms, s.0.logical, s.0.node_id.0)),
        }
    }

    fn into_base(self) -> crate::persistent::BaseName {
        (
            NamespaceId(uuid::Uuid::from_bytes(self.ns)),
            SealedName {
                token: NameToken(self.token),
                sealed: self.sealed,
            },
            CompositionId(uuid::Uuid::from_bytes(self.id)),
            CompositionId(uuid::Uuid::from_bytes(self.file)),
            self.seq.map(|(physical_ms, logical, node)| {
                PerspectiveSeq(HybridLogicalClock {
                    physical_ms,
                    logical,
                    node_id: NodeId(node),
                })
            }),
        )
    }
}

struct Session {
    created: Instant,
    last_applied: u64,
    name_checks: Vec<([u8; 16], [u8; 32])>,
    namespaces: Vec<serde_bytes::ByteBuf>,
    given: Vec<GivenPart>,
    gone: JudgedBy,
    pages: Vec<(Vec<serde_bytes::ByteBuf>, Vec<WireName>)>,
}

/// Donor side: serves this node's shard bases to peers, page by page.
pub struct BaseExportService {
    store: Arc<CompositionStore>,
    sessions: parking_lot::Mutex<HashMap<u64, Session>>,
}

impl BaseExportService {
    /// Serve bases from `store`.
    #[must_use]
    pub fn new(store: Arc<CompositionStore>) -> Self {
        Self {
            store,
            sessions: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    /// Answer one encoded [`PageRequest`] for `shard_id` with an encoded
    /// [`PageResponse`]. `None` only when the request cannot be decoded.
    #[must_use]
    pub fn serve(&self, shard_id: ShardId, request: &[u8]) -> Option<Vec<u8>> {
        let req: PageRequest = postcard::from_bytes(request).ok()?;
        let resp = self.answer(shard_id, &req);
        postcard::to_stdvec(&resp).ok()
    }

    fn answer(&self, shard_id: ShardId, req: &PageRequest) -> PageResponse {
        if req.version != TRANSFER_VERSION {
            return PageResponse::Refused(format!(
                "shard base transfer version {} is not {TRANSFER_VERSION}",
                req.version
            ));
        }
        let mut sessions = self.sessions.lock();
        sessions.retain(|_, s| s.created.elapsed() < SESSION_TTL);
        let session = if req.session == 0 {
            match self.start(shard_id) {
                Ok(s) => {
                    let id = loop {
                        let id = uuid::Uuid::new_v4().as_u64_pair().0;
                        if id != 0 && !sessions.contains_key(&id) {
                            break id;
                        }
                    };
                    sessions.insert(id, s);
                    id
                }
                Err(reason) => return PageResponse::Refused(reason),
            }
        } else {
            req.session
        };
        let Some(s) = sessions.get(&session) else {
            return PageResponse::Refused(format!("no session {session} (expired?)"));
        };
        let Some((comps, names)) = s.pages.get(req.page as usize) else {
            return PageResponse::Refused(format!("no page {}", req.page));
        };
        PageResponse::Page {
            session,
            last_applied: s.last_applied,
            pages: u32::try_from(s.pages.len()).unwrap_or(u32::MAX),
            comps: comps.clone(),
            names: names.clone(),
            name_checks: if req.page == 0 {
                s.name_checks.clone()
            } else {
                Vec::new()
            },
            namespaces: if req.page == 0 {
                s.namespaces.clone()
            } else {
                Vec::new()
            },
            given: if req.page == 0 {
                s.given.clone()
            } else {
                Vec::new()
            },
            gone: if req.page == 0 {
                s.gone.clone()
            } else {
                JudgedBy::default()
            },
        }
    }

    fn start(&self, shard_id: ShardId) -> Result<Session, String> {
        let base = self.store.with_storage_locked(|s| {
            if s.halted(shard_id).unwrap_or(true) {
                return Err("donor's own hydrator for this shard is halted".to_owned());
            }
            s.export_shard_base(shard_id).map_err(|e| e.to_string())
        })?;
        if base.last_applied.0 == 0 {
            return Err("donor has applied nothing for this shard".to_owned());
        }
        let names: HashMap<CompositionId, WireName> = base
            .names
            .iter()
            .map(|n| (n.2, WireName::from_base(n)))
            .collect();
        let mut pages = Vec::new();
        for chunk in base.compositions.chunks(PAGE_ROWS) {
            let mut comps = Vec::with_capacity(chunk.len());
            let mut page_names = Vec::new();
            for c in chunk {
                comps.push(serde_bytes::ByteBuf::from(
                    encode_composition(c).map_err(|e| e.to_string())?,
                ));
                if let Some(n) = names.get(&c.id) {
                    page_names.push(n.clone());
                }
            }
            pages.push((comps, page_names));
        }
        if pages.is_empty() {
            pages.push((Vec::new(), Vec::new()));
        }
        Ok(Session {
            created: Instant::now(),
            last_applied: base.last_applied.0,
            name_checks: base
                .name_checks
                .iter()
                .map(|(ns, c)| (*ns.0.as_bytes(), *c))
                .collect(),
            namespaces: base
                .namespaces
                .iter()
                .map(|ns| encode_namespace_create_payload(ns).into())
                .collect(),
            given: base.given,
            gone: base.gone,
            pages,
        })
    }
}

/// Sends one encoded page request to a peer and returns its response.
pub type PageCallFn = Arc<
    dyn Fn(String, ShardId, Vec<u8>) -> BoxFuture<'static, std::io::Result<Vec<u8>>> + Send + Sync,
>;

/// Receiver side: pull `shard_id`'s base from the first of `peers` that
/// serves all of it. One whose base ends before `at_least` is no use to the
/// caller: it was away too, or has not caught up.
///
/// # Errors
/// No peer served such a base; the reasons, one per peer.
pub async fn pull_shard_base(
    shard_id: ShardId,
    at_least: SequenceNumber,
    peers: &[String],
    call: &PageCallFn,
) -> Result<ShardBase, String> {
    let mut reasons = Vec::new();
    for peer in peers {
        match pull_from(shard_id, at_least, peer, call).await {
            Ok(base) => return Ok(base),
            Err(e) => reasons.push(format!("{peer}: {e}")),
        }
    }
    if reasons.is_empty() {
        return Err("no peer to pull from".to_owned());
    }
    Err(reasons.join("; "))
}

async fn pull_from(
    shard_id: ShardId,
    at_least: SequenceNumber,
    peer: &str,
    call: &PageCallFn,
) -> Result<ShardBase, String> {
    let mut base = ShardBase {
        shard_id,
        last_applied: SequenceNumber(0),
        compositions: Vec::new(),
        names: Vec::new(),
        name_checks: Vec::new(),
        namespaces: Vec::new(),
        given: Vec::new(),
        gone: JudgedBy::default(),
    };
    let (mut session, mut page, mut pages) = (0u64, 0u32, 1u32);
    while page < pages {
        let req = postcard::to_stdvec(&PageRequest {
            version: TRANSFER_VERSION,
            session,
            page,
        })
        .map_err(|e| e.to_string())?;
        let bytes = call(peer.to_owned(), shard_id, req)
            .await
            .map_err(|e| e.to_string())?;
        match postcard::from_bytes::<PageResponse>(&bytes).map_err(|e| e.to_string())? {
            PageResponse::Refused(r) => return Err(r),
            PageResponse::Page {
                session: s,
                last_applied,
                pages: n,
                comps,
                names,
                name_checks,
                namespaces,
                given,
                gone,
            } => {
                if page == 0 {
                    base.given = given;
                    base.gone = gone;
                    if last_applied < at_least.0 {
                        return Err(format!(
                            "its base ends at {last_applied}, {} is needed",
                            at_least.0
                        ));
                    }
                    base.namespaces = namespaces
                        .iter()
                        .map(|b| decode_namespace_create_payload(b))
                        .collect::<Option<_>>()
                        .ok_or("undecodable namespace record")?;
                    session = s;
                    pages = n;
                    base.last_applied = SequenceNumber(last_applied);
                    base.name_checks = name_checks
                        .into_iter()
                        .map(|(ns, c)| (NamespaceId(uuid::Uuid::from_bytes(ns)), c))
                        .collect();
                } else if s != session || last_applied != base.last_applied.0 {
                    return Err("the donor's base changed between pages".to_owned());
                }
                for c in comps {
                    base.compositions
                        .push(decode_composition(&c).map_err(|e| e.to_string())?);
                }
                base.names
                    .extend(names.into_iter().map(WireName::into_base));
            }
        }
        page += 1;
    }
    Ok(base)
}
