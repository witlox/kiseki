//! `RPCSEC_GSS` (RFC 2203), by which a Kerberos ticket says over NFS who somebody is
//! (ADR-059 D3, "NFS: Kerberos").
//!
//! The helper of a Linux client makes a context over a connection of its own, in the clear.
//! The kernel then calls in it over the mount's connection, which has TLS: only there it counts,
//! beside the certificate that says which tenant this is.

mod contexts;

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use kiseki_common::ids::OrgId;
use kiseki_common::rights::{Identity, Requester};

use crate::nfs_opening::NFS_PROGRAM;
use crate::nfs_pass::NoPass;
use crate::nfs_xdr::{auth_error, encode_reply_accepted, OpaqueAuth, RpcCallHeader};
use crate::nfs_xdr::{XdrReader, XdrWriter};
use contexts::{Contexts, Handle, Held, NUMBERS, WINDOW};

/// The flavor (RFC 5531 §8.2).
pub(crate) const RPCSEC_GSS: u32 = 6;
/// The most that a call may be that makes a context.
pub(crate) const MAX_INIT: usize = 64 * 1024;

/// `auth_stat` of RFC 5531 §9.
const AUTH_REJECTEDCRED: u32 = 2;
/// The client makes a new context then.
const CREDPROBLEM: u32 = 13;
const CTXPROBLEM: u32 = 14;
/// `accept_stat`: what follows the header cannot be read.
const GARBAGE_ARGS: u32 = 4;

/// `GSS_S_FAILURE`, for whatever is wrong with a ticket.
const FAILURE: u32 = 13 << 16;
/// `KRB5KRB_AP_ERR_BAD_INTEGRITY`. The helper of a Linux client gets a new ticket then and tries
/// once more; with any other number it does not.
const GET_ANOTHER: u32 = 0x96C7_3A1F;

pub(crate) fn unix_seconds() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |now| now.as_secs())
}

/// Somebody's ticket, as a context keeps it.
#[derive(Clone, Debug)]
pub struct Ticket {
    /// Whom it names. A ticket does not say the groups.
    pub who: Identity,
    /// The number of the service's key that opened it.
    pub key: u64,
    /// What was changed of their provider when it was shown: something later can end it.
    pub epoch: u64,
    /// It counts before this second.
    pub until: u64,
    /// A digest of it. A client makes many contexts with one.
    pub digest: [u8; 32],
}

/// What two ends that share a key say to each other.
pub trait Signs: Send + Sync {
    /// A signature of `text`.
    fn sign(&self, text: &[u8]) -> Vec<u8>;
    /// Whether `signature` is the client's, of `text`.
    fn is_signed(&self, text: &[u8], signature: &[u8]) -> bool;
    /// `text` for the client alone. `None` if there is no randomness.
    fn seal(&self, text: &[u8]) -> Option<Vec<u8>>;
    /// What the client sealed. `None` if it did not.
    fn open(&self, sealed: &[u8]) -> Option<Vec<u8>>;
}

/// A ticket was shown that holds.
pub struct Shown {
    /// It.
    pub ticket: Ticket,
    /// The context with whoever showed it.
    pub signs: Box<dyn Signs>,
    /// What proves to the client who the server is. Empty if it does not ask.
    pub answer: Vec<u8>,
    /// A digest of what the client sent: a copy of it has the same.
    pub shown: [u8; 32],
    /// A copy would be taken until this second.
    pub shown_until: u64,
}

/// Where the keys of a tenant's services are, and what is known of its people.
#[async_trait]
pub trait Tickets: Send + Sync {
    /// Who shows `token` to a service of `tenant` at `now`. Anybody can ask that: nothing is
    /// recorded, and no other node is asked about it. It says to the operator's log why somebody is
    /// refused.
    ///
    /// # Errors
    /// See [`NoPass`].
    async fn accept(&self, tenant: OrgId, token: &[u8], now: u64) -> Result<Shown, NoPass>;

    /// Who asks with `ticket` at `now`, by what holds now. That it is used is recorded once.
    ///
    /// # Errors
    /// See [`NoPass`].
    async fn judge(&self, tenant: OrgId, ticket: &Ticket, now: u64) -> Result<Requester, NoPass>;

    /// Whether `tenant` has a realm, so that a client may be told to use a ticket.
    async fn has_realm(&self, tenant: OrgId) -> Result<bool, NoPass>;
}

/// What a call in a context is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum For {
    Data,
    Init,
    Destroy,
}

/// How the arguments and the answer are protected (RFC 2203 §5.2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Service {
    /// The header is signed, and TLS has to do for the rest.
    Header,
    Signed,
    Sealed,
}

/// `rpc_gss_cred_vers_1_t`
struct Credential {
    what: For,
    number: u32,
    service: Service,
    handle: Vec<u8>,
}

impl Credential {
    /// The `auth_stat` if it is none that is taken.
    fn read(body: &[u8]) -> Result<Self, u32> {
        let mut r = XdrReader::new(body);
        let mut word = || r.read_u32().map_err(|_| CREDPROBLEM);
        if word()? != 1 {
            return Err(AUTH_REJECTEDCRED);
        }
        let what = match word()? {
            0 => For::Data,
            1 => For::Init,
            3 => For::Destroy,
            // More than one step is not offered.
            _ => return Err(CREDPROBLEM),
        };
        let number = word()?;
        let service = match (word()?, what) {
            (2, _) => Service::Signed,
            (3, _) => Service::Sealed,
            // It says nothing when a context is made.
            (1, _) | (_, For::Init) => Service::Header,
            _ => return Err(CREDPROBLEM),
        };
        let handle = r.read_opaque().map_err(|_| CREDPROBLEM)?;
        if r.remaining() != 0 {
            return Err(CREDPROBLEM);
        }
        Ok(Self {
            what,
            number,
            service,
            handle,
        })
    }
}

/// A call, up to its arguments.
struct Read<'a> {
    /// The header with the credential, which is what the client signs.
    signed: &'a [u8],
    credential: Vec<u8>,
    verifier: OpaqueAuth,
    arguments: &'a [u8],
}

impl<'a> Read<'a> {
    fn of(message: &'a [u8]) -> Option<Self> {
        let mut r = XdrReader::new(message);
        for _ in 0..6 {
            r.read_u32().ok()?;
        }
        let credential = OpaqueAuth::decode(&mut r).ok()?.body;
        let signed = &message[..message.len() - r.remaining()];
        let verifier = OpaqueAuth::decode(&mut r).ok()?;
        let arguments = &message[message.len() - r.remaining()..];
        Some(Self {
            signed,
            credential,
            verifier,
            arguments,
        })
    }
}

/// A call in a context, whose header its owner has signed.
pub(crate) struct Call<'m> {
    /// The call as it would be without a context. `None` if its arguments are not what the owner
    /// signed or sealed.
    pub(crate) plain: Option<Cow<'m, [u8]>>,
    handle: Handle,
    held: Arc<Held>,
    number: u32,
    service: Service,
    ends: bool,
}

/// What becomes of a call with this flavor.
pub(crate) enum Asked<'m> {
    Call(Call<'m>),
    /// It is answered with this.
    Answer(Vec<u8>),
    /// It has been here before. It is not answered, and the connection ends, so that the client
    /// sends anew what it still waits for.
    Again,
}

/// The contexts of a tenant at this node, for all its listeners.
pub struct Gss {
    tenant: OrgId,
    tickets: Arc<dyn Tickets>,
    contexts: Contexts,
}

impl Gss {
    /// Whoever comes to the listeners of `tenant` can show a ticket to `tickets`.
    #[must_use]
    pub fn new(tenant: OrgId, tickets: Arc<dyn Tickets>) -> Self {
        Self {
            tenant,
            tickets,
            contexts: Contexts::new(),
        }
    }

    /// Whether `header` and `flavor` can be of a call that makes a context.
    pub(crate) fn may_begin(header: &RpcCallHeader, flavor: u32) -> bool {
        flavor == RPCSEC_GSS && (header.program, header.procedure) == (NFS_PROGRAM, 0)
    }

    /// The answer to `message` if it makes a context. Nothing else is done in the clear.
    pub(crate) async fn begin(
        &self,
        header: &RpcCallHeader,
        message: &[u8],
        now: u64,
    ) -> Option<Vec<u8>> {
        let read = Read::of(message)?;
        let credential = Credential::read(&read.credential).ok()?;
        if credential.what != For::Init || !Self::may_begin(header, RPCSEC_GSS) {
            return None;
        }
        Some(self.init(header.xid, read.arguments, now).await)
    }

    async fn init(&self, xid: u32, arguments: &[u8], now: u64) -> Vec<u8> {
        let refused = |minor: u32| {
            let mut w = XdrWriter::new();
            encode_reply_accepted(&mut w, xid, 0);
            // No handle, the two numbers, a window, no token.
            for word in [0, FAILURE, minor, WINDOW, 0] {
                w.write_u32(word);
            }
            w.into_bytes()
        };
        let token = XdrReader::new(arguments).read_opaque().unwrap_or_default();
        let shown = match self.tickets.accept(self.tenant, &token, now).await {
            Ok(shown) => shown,
            Err(NoPass::Over) => return refused(GET_ANOTHER),
            // Another ticket would not help.
            Err(NoPass::Unavailable) => return refused(0),
        };
        if !(self.contexts).is_new(shown.shown, shown.shown_until, now) {
            return refused(GET_ANOTHER);
        }
        let handle: Handle = crate::nfs4_state::random();
        let window = shown.signs.sign(&WINDOW.to_be_bytes());
        let held = Held::new(shown.ticket, shown.signs);
        self.contexts.made(handle, held, now);
        let mut w = signed_by(xid, &window);
        w.write_u32(0);
        w.write_opaque(&handle);
        for word in [0, 0, WINDOW] {
            w.write_u32(word);
        }
        w.write_opaque(&shown.answer);
        w.into_bytes()
    }

    /// What `message` is, which came over TLS to a listener of `tenant` at `now`.
    pub(crate) async fn asked<'m>(
        &self,
        tenant: OrgId,
        header: &RpcCallHeader,
        message: &'m [u8],
        now: u64,
    ) -> Asked<'m> {
        let no = |why| Asked::Answer(auth_error(header.xid, why));
        let Some(read) = Read::of(message).filter(|_| tenant == self.tenant) else {
            return no(CREDPROBLEM);
        };
        let credential = match Credential::read(&read.credential) {
            Ok(credential) => credential,
            Err(why) => return no(why),
        };
        if credential.what == For::Init {
            let begun = self.begin(header, message, now).await;
            return begun.map_or_else(|| no(CREDPROBLEM), Asked::Answer);
        }
        let handle = Handle::try_from(credential.handle.as_slice()).ok();
        let held = handle.and_then(|handle| Some((handle, self.contexts.get(&handle, now)?)));
        let Some((handle, held)) = held else {
            return no(CREDPROBLEM);
        };
        let verifier = &read.verifier;
        if verifier.flavor != RPCSEC_GSS || !held.signs.is_signed(read.signed, &verifier.body) {
            return no(CREDPROBLEM);
        }
        if credential.number >= NUMBERS {
            return no(CTXPROBLEM);
        }
        if !held.is_new(credential.number) {
            return Asked::Again;
        }
        self.contexts.is_used(&handle, now);
        let ends = credential.what == For::Destroy;
        // Linux does not wrap what ends a context.
        let service = if ends {
            Service::Header
        } else {
            credential.service
        };
        let plain = match service {
            Service::Header => Some(message.into()),
            _ => unwrapped(held.signs.as_ref(), service, credential.number, &read)
                // The header without a credential and a verifier.
                .map(|body| [&message[..24], &[0; 16], &body[4..]].concat().into()),
        };
        Asked::Call(Call {
            plain,
            handle,
            held,
            number: credential.number,
            service,
            ends: ends && header.procedure == 0,
        })
    }

    /// Who `call` is by, by what holds now.
    pub(crate) async fn who(&self, call: &Call<'_>, now: u64) -> Result<Requester, NoPass> {
        let judged = self
            .tickets
            .judge(self.tenant, &call.held.ticket, now)
            .await;
        if matches!(judged, Err(NoPass::Over)) {
            self.contexts.end(&call.handle);
        }
        judged
    }

    /// Whether `ticket`, by which somebody has a lock, counts at `at`, or this node cannot tell.
    pub(crate) async fn may_count(&self, ticket: &Ticket, at: u64) -> bool {
        let judged = self.tickets.judge(self.tenant, ticket, at).await;
        !matches!(judged, Err(NoPass::Over))
    }

    /// The context of `call` ends if that is what it asks for.
    pub(crate) fn end(&self, call: &Call<'_>) -> bool {
        if call.ends {
            self.contexts.end(&call.handle);
        }
        call.ends
    }

    pub(crate) async fn has_realm(&self) -> Result<bool, NoPass> {
        self.tickets.has_realm(self.tenant).await
    }
}

/// The arguments of `read` as they were before its owner protected them, behind their number.
fn unwrapped(signs: &dyn Signs, service: Service, number: u32, read: &Read<'_>) -> Option<Vec<u8>> {
    let mut r = XdrReader::new(read.arguments);
    let body = r.read_opaque().ok()?;
    let body = if service == Service::Sealed {
        signs.open(&body)?
    } else {
        let signature = r.read_opaque().ok()?;
        signs.is_signed(&body, &signature).then_some(body)?
    };
    // Its number is in it once more, or an old body would go with a new header.
    body.starts_with(&number.to_be_bytes()).then_some(body)
}

/// The beginning of an answer with `signature` as its verifier.
fn signed_by(xid: u32, signature: &[u8]) -> XdrWriter {
    let mut w = XdrWriter::new();
    // REPLY, MSG_ACCEPTED
    for word in [xid, 1, 0, RPCSEC_GSS] {
        w.write_u32(word);
    }
    w.write_opaque(signature);
    w
}

impl Call<'_> {
    /// Whether the ticket names `who`.
    pub(crate) fn is_of(&self, who: &Identity) -> bool {
        let named = &self.held.ticket.who;
        (&named.issuer, &named.subject) == (&who.issuer, &who.subject)
    }

    pub(crate) fn ticket(&self) -> Arc<Ticket> {
        Arc::clone(&self.held.ticket)
    }

    /// The answer to it if it is not to be done because of its context.
    pub(crate) fn refused(xid: u32) -> Vec<u8> {
        auth_error(xid, CREDPROBLEM)
    }

    /// The answer to what cannot be read.
    pub(crate) fn unreadable(&self, xid: u32) -> Option<Vec<u8>> {
        let mut w = XdrWriter::new();
        encode_reply_accepted(&mut w, xid, GARBAGE_ARGS);
        self.answer(&w.into_bytes())
    }

    /// `plain`, an answer as it would be without a context, for this call. `None` if it cannot be
    /// sealed.
    pub(crate) fn answer(&self, plain: &[u8]) -> Option<Vec<u8>> {
        /// The xid, `REPLY`, `MSG_ACCEPTED`, an empty verifier, and then how it went.
        const HEADER: usize = 20;
        let signs = self.held.signs.as_ref();
        let mut r = XdrReader::new(plain);
        let xid = r.read_u32().ok()?;
        let accepted = r.read_u32().ok()? == 1 && r.read_u32().ok()? == 0;
        if !accepted {
            return Some(plain.to_vec());
        }
        let (how, results) = plain.get(HEADER..)?.split_at_checked(4)?;
        let number = self.number.to_be_bytes();
        let mut w = signed_by(xid, &signs.sign(&number));
        w.write_opaque_fixed(how);
        // Only what a procedure answered is protected (RFC 2203 §5.3.3.2).
        if self.service == Service::Header || how != [0; 4] {
            w.write_opaque_fixed(results);
            return Some(w.into_bytes());
        }
        let body = [&number, results].concat();
        if self.service == Service::Signed {
            w.write_opaque(&body);
            w.write_opaque(&signs.sign(&body));
        } else {
            w.write_opaque(&signs.seal(&body)?);
        }
        Some(w.into_bytes())
    }
}

#[cfg(test)]
mod tests;
