//! What an `NFSv4` server remembers of its clients: their sessions, the files that they
//! have open and the ranges that they have locked (RFC 8881 §8, §9).
//!
//! Everything belongs to a client, and a client to whoever made it (ADR-059 D3): for
//! anybody else it is not there. But a machine whose users have Kerberos tickets makes one
//! session for all of them. They use it on the machine's connections, and what one of them
//! has open or locked is not there for the others. It is kept in the memory of this node only, so a client
//! that comes to another node, or back after a restart, starts anew.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use kiseki_common::ids::CompositionId;
use kiseki_common::locks::LockOrDie;
use kiseki_common::rights::Whose;
use tokio::time::Instant;

use crate::nfs4_server::nfs4_status;
use crate::nfs_gss::{Gss, Ticket};
use crate::nfs_lock::{Locked, Range};
use crate::nfs_ops::FileHandle;

/// How long a client that says nothing keeps what it has, whoever wants it.
pub(crate) const LEASE: Duration = Duration::from_secs(90);
/// After that it keeps it until somebody else wants it, as a machine that was cut off or
/// asleep would lose its locks for nothing. But not for ever.
const FORGOTTEN: Duration = Duration::from_secs(24 * 3600);
/// How many clients one identity, or all without one, may have. A client is a machine.
const MAX_CLIENTS: usize = if cfg!(test) { 8 } else { 16 * 1024 };
/// How much is kept for them, in parts of about 256 bytes: see [`weight`].
const MAX_HELD: usize = if cfg!(test) { 16 } else { 1024 * 1024 };
/// How many ranges of one file they may lock. All of them are looked through for each lock.
const MAX_RANGES: usize = if cfg!(test) { 8 } else { 16 * 1024 };
const MAX_SESSIONS: usize = 4;
/// How many sessions a connection is bound to. A client that needs another binds it again.
const MAX_BOUND: usize = 2 * MAX_SESSIONS;
/// How many calls of a session may be under way.
pub(crate) const SLOTS: u32 = 8;
/// The longest answer that is kept for a client that asks again. What changes something is
/// answered with less.
pub(crate) const MAX_KEPT: usize = if cfg!(test) { 512 } else { 4 * 1024 };

/// What an open, an owner of locks or an answer weighs, by the name or the bytes in it. A
/// locked range weighs one.
const fn weight(bytes: usize) -> usize {
    1 + bytes / 128
}

/// Stateid — identifies an open file or lock state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StateId(pub [u8; 16]);

impl StateId {
    /// Everything but the first four bytes, which count its changes.
    fn other(&self) -> Other {
        let mut other = [0; 12];
        other.copy_from_slice(&self.0[4..]);
        other
    }

    fn changes(&self) -> u32 {
        let [a, b, c, d, ..] = self.0;
        u32::from_be_bytes([a, b, c, d])
    }

    fn of(other: Other, changes: u32) -> Self {
        let mut id = [0; 16];
        id[..4].copy_from_slice(&changes.to_be_bytes());
        id[4..].copy_from_slice(&other);
        Self(id)
    }
}

type Other = [u8; 12];
pub(crate) type SessionId = [u8; 16];
/// Of a client's certificate.
pub(crate) type Key = [u8; 32];
/// What a client calls itself. One without an identity has nothing but that, which others can
/// guess, so the key of its certificate is a part of it.
type Name = (Option<Key>, Vec<u8>);

/// The sessions whose makers asked for something in them on a connection. Whoever else is on
/// it may use them.
#[derive(Default)]
pub(crate) struct Bound(Mutex<VecDeque<SessionId>>);

impl Bound {
    fn all(&self) -> MutexGuard<'_, VecDeque<SessionId>> {
        self.0.lock().lock_or_die("nfs4_state.bound")
    }

    fn has(&self, session: &SessionId) -> bool {
        self.all().contains(session)
    }

    fn add(&self, session: SessionId) {
        let mut all = self.all();
        if !all.contains(&session) {
            all.push_back(session);
            if all.len() > MAX_BOUND {
                all.pop_front();
            }
        }
    }
}

/// What a client can show when it connects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ShownAs {
    /// Nothing: there is no TLS.
    #[default]
    Nothing,
    /// A certificate of the tenant.
    Certificate,
    /// A pass, in a certificate of its own.
    Pass,
}

/// How a call came.
#[derive(Clone, Default)]
pub(crate) struct Way {
    /// What the client showed when it connected.
    pub(crate) shown: ShownAs,
    /// Of a connection on which more than one may ask. `None` if it has an identity itself.
    pub(crate) bound: Option<Arc<Bound>>,
    /// Of whom has no identity, if there is TLS.
    pub(crate) key: Option<Key>,
    /// Where tickets are judged, if the client may show them.
    pub(crate) gss: Option<Arc<Gss>>,
    /// The ticket that says who asks.
    pub(crate) ticket: Option<Arc<Ticket>>,
    /// When it came, in seconds since 1970.
    pub(crate) at: u64,
}

/// Who asks.
#[derive(Clone)]
pub(crate) struct By {
    whose: Arc<Whose>,
    pub(crate) way: Way,
}

impl By {
    pub(crate) fn new(whose: Whose, way: Way) -> Self {
        let whose = Arc::new(whose);
        Self { whose, way }
    }

    /// Somebody else may ask on this connection, in the sessions of whoever made them there.
    fn is_bound(&self, session: &SessionId) -> bool {
        let bound = self.way.bound.as_ref();
        bound.is_some_and(|bound| bound.has(session))
    }

    fn bind(&self, session: SessionId) {
        if let Some(bound) = &self.way.bound {
            bound.add(session);
        }
    }
}

/// Who asks in a session of a client.
#[derive(Clone)]
pub(crate) struct User {
    pub(crate) client: u64,
    by: By,
}

impl User {
    #[cfg(test)]
    pub(crate) const fn new(client: u64, by: By) -> Self {
        Self { client, by }
    }

    fn is(&self, client: u64, whose: &Arc<Whose>) -> bool {
        (self.client, &self.by.whose) == (client, whose)
    }
}

/// Somebody who has locks and showed a ticket for them.
struct Holder {
    /// The last one that they showed.
    ticket: Arc<Ticket>,
    /// When it was found that it does not count any more, before its time.
    over: Option<u64>,
    /// How many owners of locks are theirs.
    owners: usize,
}

impl Holder {
    /// Their locks give way. A client gives a lock back with the ticket of whoever has it, and
    /// cannot when that is over.
    fn gives_way(&self, at: u64) -> bool {
        let over = self.over.unwrap_or(u64::MAX).min(self.ticket.until);
        at >= over.saturating_add(LEASE.as_secs())
    }

    /// They showed this one, and it counts.
    fn shows(&mut self, ticket: &Arc<Ticket>) {
        if self.over.is_some() || ticket.until > self.ticket.until {
            self.ticket = Arc::clone(ticket);
            self.over = None;
        }
    }
}

struct Client {
    whose: Arc<Whose>,
    name: Name,
    /// Which start of it this is.
    start: [u8; 8],
    seen: Instant,
    /// How many of its calls are under way.
    calls: usize,
    /// The number by which it asked for its latest session, and that session. It has heard
    /// its own number then.
    confirmed: Option<(u32, SessionId)>,
    /// The oldest first.
    sessions: Vec<SessionId>,
    opens: HashSet<Other>,
    owners: HashSet<Other>,
    holders: HashMap<Arc<Whose>, Holder>,
}

impl Client {
    /// Its lease is over. It lasts while one of its calls is done (RFC 8881 §8.3).
    fn is_silent(&self, now: Instant, since: Duration) -> bool {
        self.calls == 0 && now.duration_since(self.seen) > since
    }
}

/// The clients of one identity, or of all without one.
#[derive(Default)]
struct Theirs {
    clients: HashSet<u64>,
    names: HashMap<Name, Starts>,
    held: usize,
}

/// The starts of a machine that are known: the one that has had a session, and a later one
/// that has not yet.
#[derive(Clone, Copy, Default)]
struct Starts {
    confirmed: Option<u64>,
    new: Option<u64>,
}

struct Session {
    client: u64,
    slots: [Slot; SLOTS as usize],
}

/// What was last asked in one slot of a session (RFC 8881 §2.10.6). A client that had no
/// answer asks again with the same number, and what it asked for is not done twice.
#[derive(Default)]
struct Slot {
    last: u32,
    /// Who asked, and for what. Linux may take the number of a call that it gave up for
    /// another one, and must not have the answer to the first for it.
    whose: Option<Arc<Whose>>,
    digest: Digest,
    busy: bool,
    /// The client wants the answer kept.
    keep: bool,
    answer: Option<Vec<u8>>,
}

impl Slot {
    fn weight(&self) -> usize {
        let answer = self.answer.as_ref();
        answer.map_or(0, |answer| weight(answer.len()))
    }
}

/// What tells two calls of the same one apart, by chance and not against somebody who wants
/// to mislead only themselves: the length, and two checksums that have nothing in common.
type Digest = (usize, u32, u32);

/// `SEQUENCE`, and what follows it.
pub(crate) struct Call {
    pub(crate) session: SessionId,
    pub(crate) slot: u32,
    pub(crate) number: u32,
    /// The client wants the answer kept.
    pub(crate) keep: bool,
    pub(crate) digest: Digest,
}

pub(crate) fn digest(call: &[u8]) -> Digest {
    (call.len(), crc32c::crc32c(call), crc32fast::hash(call))
}

/// What comes of a call in a session.
pub(crate) enum Begun<'a> {
    /// It is to be done.
    New(Turn<'a>),
    /// It was done, and this was the answer.
    Before(Vec<u8>),
    /// It was done, and the answer was not kept.
    Forgotten,
}

/// A call under way, in its slot. It is over when this is dropped.
pub(crate) struct Turn<'a> {
    of: &'a SessionManager,
    session: SessionId,
    slot: usize,
    pub(crate) user: User,
}

impl Turn<'_> {
    /// The call is over, and this is its answer.
    pub(crate) fn answered(self, answer: &[u8]) {
        self.of.keep(&self, answer);
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut state = self.of.state();
        // It may have ended its own session.
        if let Some(slot) = state.slot(self) {
            slot.busy = false;
        }
        if let Some(client) = state.clients.get_mut(&self.user.client) {
            client.calls -= 1;
            client.seen = Instant::now();
        }
    }
}

/// A file that a client has open for one of its owners. To open it again for that one
/// changes this and makes no other (RFC 8881 §9.10): the client counts how often.
struct Open {
    client: u64,
    whose: Arc<Whose>,
    owner: Vec<u8>,
    file: FileHandle,
    changes: u32,
    /// Who locked something through it.
    owners: HashSet<Other>,
}

impl Open {
    fn key(&self) -> (OwnerKey, FileHandle) {
        let whose = Arc::clone(&self.whose);
        ((self.client, whose, self.owner.clone()), self.file)
    }
}

/// An owner of opens or locks: its client, whose it is, and what the client calls it.
type OwnerKey = (u64, Arc<Whose>, Vec<u8>);

/// Who holds locks of one file.
struct LockOwner {
    client: u64,
    whose: Arc<Whose>,
    name: Vec<u8>,
    file: CompositionId,
    /// The open that the first lock was asked for with: they end together.
    open: Other,
    changes: u32,
    /// Its locks gave way to somebody else's. It is remembered so that whoever thinks that
    /// they have them hears it.
    lost: bool,
}

impl LockOwner {
    fn key(&self) -> OwnerKey {
        (self.client, Arc::clone(&self.whose), self.name.clone())
    }
}

#[derive(Default)]
struct File {
    /// By whose client it is.
    locked: HashMap<Arc<Whose>, Locked<Other>>,
    owners: HashMap<OwnerKey, Other>,
}

#[derive(Default)]
struct State {
    clients: HashMap<u64, Client>,
    of: HashMap<Arc<Whose>, Theirs>,
    /// When it was last looked who is gone.
    swept: Option<Instant>,
    sessions: HashMap<SessionId, Session>,
    opens: HashMap<Other, Open>,
    /// Which open is whose, and of what.
    opened: HashMap<(OwnerKey, FileHandle), Other>,
    owners: HashMap<Other, LockOwner>,
    files: HashMap<CompositionId, File>,
}

/// Who asks for a lock.
pub(crate) enum Locker {
    /// By a file that it has open, for an owner that may be new.
    Open { open: StateId, owner: Vec<u8> },
    /// By an earlier lock.
    Lock(StateId),
}

/// Whose locks make way for another.
#[derive(Default)]
struct Gone {
    /// Clients whose lease is over.
    clients: HashSet<u64>,
    /// Owners whose tickets are over.
    owners: HashSet<Other>,
}

/// Why there is no lock.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoLock {
    /// Somebody has this range, exclusively or not.
    Held(Range, bool),
    /// An `NFS4ERR`.
    Status(u32),
}

/// Who has a lock with a ticket.
pub(crate) struct Held {
    client: u64,
    whose: Arc<Whose>,
    pub(crate) ticket: Arc<Ticket>,
}

/// What the server remembers of all clients of one listener.
#[derive(Default)]
pub struct SessionManager(Mutex<State>);

/// The next number of a state that changed. Zero means "the latest" on the wire.
fn after(changes: u32) -> u32 {
    changes.checked_add(1).unwrap_or(1)
}

pub(crate) fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    bytes.copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[16 - N..]);
    bytes
}

impl SessionManager {
    /// Of a server that has just started.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().lock_or_die("nfs4_state.state")
    }

    /// The number of the client that `whose` calls `name`, and what it is to call its next
    /// session, if it had one before. Another start of it is another client, which takes the
    /// place of the earlier one when it has a session.
    ///
    /// # Errors
    /// There are too many.
    pub(crate) fn client(
        &self,
        by: &By,
        name: &[u8],
        start: [u8; 8],
    ) -> Result<(u64, Option<u32>), u32> {
        let whose = &by.whose;
        let name = (by.way.key, name.to_vec());
        let mut state = self.state();
        let now = Instant::now();
        state.sweep(now);
        let starts = state.of.get(whose).and_then(|t| t.names.get(&name));
        let starts = starts.copied().unwrap_or_default();
        for id in [starts.confirmed, starts.new].into_iter().flatten() {
            let there = state.clients.get_mut(&id);
            if let Some(client) = there.filter(|client| client.start == start) {
                if client.confirmed.is_some() {
                    client.seen = now;
                }
                return Ok((id, client.confirmed.map(|(last, _)| last.wrapping_add(1))));
            }
        }
        match starts {
            Starts { new: Some(new), .. } => state.forget(new),
            // It takes the place of the one before.
            Starts {
                confirmed: Some(_), ..
            } => {}
            _ => state.room_for_one_more(whose, now)?,
        }
        let id = u64::from_be_bytes(random());
        let client = Client {
            whose: Arc::clone(whose),
            name: name.clone(),
            start,
            seen: now,
            calls: 0,
            confirmed: None,
            sessions: Vec::new(),
            opens: HashSet::new(),
            owners: HashSet::new(),
            holders: HashMap::new(),
        };
        state.clients.insert(id, client);
        let theirs = state.of.entry(Arc::clone(whose)).or_default();
        theirs.clients.insert(id);
        theirs.names.entry(name).or_default().new = Some(id);
        Ok((id, None))
    }

    /// The session of `client` that it asks for by `number`. If it had no answer and asks
    /// again, that is the same one.
    ///
    /// # Errors
    /// `whose` has no such client.
    pub(crate) fn create_session(
        &self,
        by: &By,
        client: u64,
        number: u32,
    ) -> Result<SessionId, u32> {
        let whose = &by.whose;
        let mut state = self.state();
        let made = state.client_of(whose, client)?;
        if let Some((last, session)) = made.confirmed {
            if last == number && made.sessions.contains(&session) {
                by.bind(session);
                return Ok(session);
            }
        }
        let id = random();
        made.confirmed = Some((number, id));
        made.sessions.push(id);
        let surplus = made.sessions.len().saturating_sub(MAX_SESSIONS);
        let surplus = made.sessions[..surplus].to_vec();
        let name = made.name.clone();
        for session in surplus {
            state.end_session(client, &session);
        }
        let session = Session {
            client,
            slots: Default::default(),
        };
        state.sessions.insert(id, session);
        let starts = state.of.get_mut(whose).and_then(|t| t.names.get_mut(&name));
        let starts = starts.map(|starts| {
            let now = Starts {
                confirmed: Some(client),
                new: starts.new.filter(|new| *new != client),
            };
            std::mem::replace(starts, now)
        });
        let before = starts.and_then(|starts| starts.confirmed);
        if let Some(before) = before.filter(|before| *before != client) {
            state.forget(before);
        }
        by.bind(id);
        Ok(id)
    }

    /// The connection of whoever made the session is one of those on which its users ask. The
    /// client's lease begins anew.
    pub(crate) fn bind(&self, by: &By, id: &SessionId) -> bool {
        let mut state = self.state();
        let client = state.sessions.get(id).map(|session| session.client);
        let there = client.is_some_and(|client| state.client_of(&by.whose, client).is_ok());
        if there {
            by.bind(*id);
        }
        there
    }

    /// Begin a call in a slot of a session, whose client's lease begins anew.
    ///
    /// # Errors
    /// There is no such session or slot, or it is not the turn of this number. Or the
    /// machine has to bind the session to this connection first.
    pub(crate) fn begin(&self, by: &By, call: &Call) -> Result<Begun<'_>, u32> {
        let &Call {
            session,
            slot,
            number,
            keep,
            digest,
        } = call;
        let mut guard = self.state();
        let state = &mut *guard;
        let there = state.sessions.get_mut(&session);
        let there = there.ok_or(nfs4_status::NFS4ERR_BADSESSION)?;
        let id = there.client;
        let client = state.clients.get_mut(&id);
        let client = client.ok_or(nfs4_status::NFS4ERR_BADSESSION)?;
        let made_it = client.whose == by.whose;
        if !made_it && by.way.bound.is_none() {
            return Err(nfs4_status::NFS4ERR_BADSESSION);
        }
        // Whoever may not use it here hears that, whatever else is wrong.
        let bound = made_it || by.is_bound(&session);
        let no = |status| {
            Err(if bound {
                status
            } else {
                nfs4_status::NFS4ERR_CONN_NOT_BOUND_TO_SESSION
            })
        };
        let slot = usize::try_from(slot).unwrap_or(usize::MAX);
        let Some(there) = there.slots.get_mut(slot) else {
            return no(nfs4_status::NFS4ERR_BADSLOT);
        };
        let next = there.last.wrapping_add(1);
        if number == next {
            if !bound {
                return no(nfs4_status::NFS4ERR_CONN_NOT_BOUND_TO_SESSION);
            }
        } else if number != there.last || there.last == 0 {
            return no(nfs4_status::NFS4ERR_SEQ_MISORDERED);
        } else if there.whose.as_ref() != Some(&by.whose) || there.digest != digest {
            return no(nfs4_status::NFS4ERR_SEQ_FALSE_RETRY);
        }
        if there.busy {
            // The one before is still being done, also if its connection is gone: nothing
            // is done after it that the client means to come after it.
            return Err(nfs4_status::NFS4ERR_DELAY);
        }
        client.seen = Instant::now();
        if made_it {
            by.bind(session);
        }
        if let (Some(ticket), Some(holder)) = (&by.way.ticket, client.holders.get_mut(&by.whose)) {
            holder.shows(ticket);
        }
        if number != next {
            let answer = there.answer.clone();
            return Ok(answer.map_or(Begun::Forgotten, Begun::Before));
        }
        client.calls += 1;
        let turn = Turn {
            of: self,
            session,
            slot,
            user: User {
                client: id,
                by: by.clone(),
            },
        };
        let slot = Slot {
            last: number,
            whose: Some(Arc::clone(&by.whose)),
            digest,
            busy: true,
            keep,
            answer: None,
        };
        let before = std::mem::replace(there, slot);
        state.holds_less(id, before.weight());
        if made_it {
            state.has_key(id, by.way.key);
        }
        Ok(Begun::New(turn))
    }

    fn keep(&self, turn: &Turn<'_>, answer: &[u8]) {
        let mut state = self.state();
        let kept = answer.len() <= MAX_KEPT && state.slot(turn).is_some_and(|slot| slot.keep);
        if kept && state.holds_more(turn.user.client, weight(answer.len())) {
            if let Some(slot) = state.slot(turn) {
                slot.answer = Some(answer.to_vec());
            }
        }
    }

    pub(crate) fn destroy_session(&self, by: &By, id: &SessionId) -> bool {
        let mut state = self.state();
        let client = state.sessions.get(id).map(|s| s.client);
        let client = client.filter(|client| state.client_of(&by.whose, *client).is_ok());
        if let Some(client) = client {
            state.end_session(client, id);
        }
        client.is_some()
    }

    /// The client is gone, with everything that it has.
    ///
    /// # Errors
    /// `whose` has no such client, or it has something still.
    pub(crate) fn destroy_client(&self, by: &By, client: u64) -> Result<(), u32> {
        let mut state = self.state();
        let there = state.client_of(&by.whose, client)?;
        if !(there.sessions.is_empty() && there.opens.is_empty()) {
            return Err(nfs4_status::NFS4ERR_CLIENTID_BUSY);
        }
        state.forget(client);
        Ok(())
    }

    /// `user` opens `file` for `owner`.
    ///
    /// # Errors
    /// The client is gone since the call began, or has too many files open.
    pub(crate) fn open_file(
        &self,
        user: &User,
        owner: &[u8],
        file: FileHandle,
    ) -> Result<StateId, u32> {
        let client = user.client;
        let mut state = self.state();
        // It asks again, and hears that it has no session.
        if !state.clients.contains_key(&client) {
            return Err(nfs4_status::NFS4ERR_DELAY);
        }
        let whose = &user.by.whose;
        let key = ((client, Arc::clone(whose), owner.to_vec()), file);
        if let Some(id) = state.opened.get(&key).copied() {
            let open = state.opens.get_mut(&id);
            let open = open.ok_or(nfs4_status::NFS4ERR_SERVERFAULT)?;
            open.changes = after(open.changes);
            return Ok(StateId::of(id, open.changes));
        }
        if !state.holds_more(client, weight(owner.len())) {
            return Err(nfs4_status::NFS4ERR_SERVERFAULT);
        }
        let open = Open {
            client,
            whose: Arc::clone(whose),
            owner: owner.to_vec(),
            file,
            // Linux waits 5 s for the one before if a new state has another number.
            changes: 1,
            owners: HashSet::new(),
        };
        let id = random();
        state.opened.insert(key, id);
        state.opens.insert(id, open);
        if let Some(client) = state.clients.get_mut(&client) {
            client.opens.insert(id);
        }
        Ok(StateId::of(id, 1))
    }

    /// The file is closed, and what was locked through this open is free.
    ///
    /// # Errors
    /// `user` has no such open, or has opened the file again since.
    pub(crate) fn close_file(&self, user: &User, id: &StateId) -> Result<(), u32> {
        let mut state = self.state();
        state.open_now(user, id)?;
        state.forget_open(id.other());
        Ok(())
    }

    /// The client has the file open for less than before. What for is not kept, since each
    /// read and write is judged.
    ///
    /// # Errors
    /// As [`Self::close_file`].
    pub(crate) fn downgrade(&self, user: &User, id: &StateId) -> Result<StateId, u32> {
        let mut state = self.state();
        let open = state.open_now(user, id)?;
        open.changes = after(open.changes);
        Ok(StateId::of(id.other(), open.changes))
    }

    /// Whether `user` has the state `id`, of a file or of locks.
    ///
    /// # Errors
    /// They have not, or no more.
    pub(crate) fn knows(&self, user: &User, id: &StateId) -> Result<(), u32> {
        let state = self.state();
        let id = id.other();
        let open = state.opens.get(&id);
        if open.is_some_and(|open| user.is(open.client, &open.whose)) {
            return Ok(());
        }
        let owner = state.owners.get(&id);
        match owner.filter(|owner| user.is(owner.client, &owner.whose)) {
            Some(owner) if owner.lost => Err(nfs4_status::NFS4ERR_EXPIRED),
            Some(_) => Ok(()),
            None => Err(nfs4_status::NFS4ERR_BAD_STATEID),
        }
    }

    /// Whether `id` is of locks that gave way to somebody else's: what is read or written for
    /// them would be beside whoever has them now.
    pub(crate) fn is_lost(&self, id: &StateId) -> bool {
        let state = self.state();
        state.owners.get(&id.other()).is_some_and(|o| o.lost)
    }

    /// Lock `range` of `file`, whose handle is `handle`.
    ///
    /// # Errors
    /// Somebody else has a part of it, or `user` has not what they say that they have.
    pub(crate) fn lock(
        &self,
        user: &User,
        (handle, file): (&FileHandle, CompositionId),
        locker: Locker,
        write: bool,
        range: Range,
    ) -> Result<StateId, NoLock> {
        let client = user.client;
        let mut state = self.state();
        let unknown = || NoLock::Status(nfs4_status::NFS4ERR_BAD_STATEID);
        let by = match &locker {
            Locker::Lock(id) => Some(state.owner(user, file, id).map_err(NoLock::Status)?),
            Locker::Open { open, owner } => {
                let there = state.opens.get(&open.other());
                let there = there.filter(|o| user.is(o.client, &o.whose) && o.file == *handle);
                there.ok_or_else(unknown)?;
                state.owner_called(user, file, owner)
            }
        };
        let gone = state.in_the_way((user, by), file, write, range)?;
        let new = match &locker {
            Locker::Open { owner, .. } if by.is_none() => weight(owner.len()),
            _ => 0,
        };
        if !state.may_lock_one_more(client, file, new) {
            return Err(NoLock::Status(nfs4_status::NFS4ERR_SERVERFAULT));
        }
        for client in gone.clients {
            state.forget(client);
        }
        state.lose(file, gone.owners);
        let by = match (by, locker) {
            (Some(by), _) => by,
            (None, Locker::Open { open, owner }) => {
                let by = random();
                let open = open.other();
                state.holds_more(client, new);
                if let Some(open) = state.opens.get_mut(&open) {
                    open.owners.insert(by);
                }
                if let Some(client) = state.clients.get_mut(&client) {
                    client.owners.insert(by);
                    if let Some(ticket) = &user.by.way.ticket {
                        let whose = Arc::clone(&user.by.whose);
                        let holder = client.holders.entry(whose).or_insert_with(|| Holder {
                            ticket: Arc::clone(ticket),
                            over: None,
                            owners: 0,
                        });
                        holder.owners += 1;
                    }
                }
                let owner = LockOwner {
                    client,
                    whose: Arc::clone(&user.by.whose),
                    name: owner,
                    file,
                    open,
                    changes: 0,
                    lost: false,
                };
                let there = state.files.entry(file).or_default();
                there.owners.insert(owner.key(), by);
                state.owners.insert(by, owner);
                by
            }
            (None, Locker::Lock(_)) => return Err(unknown()),
        };
        state.ranges(client, file, |locked| locked.lock(by, write, range));
        state.changed(by).ok_or_else(unknown)
    }

    /// A ticket that is in the way of this lock and has time left, with whose it is: it may
    /// have stopped counting before.
    pub(crate) fn ticket_in_the_way(
        &self,
        user: &User,
        file: CompositionId,
        write: bool,
        range: Range,
    ) -> Option<Held> {
        let state = self.state();
        let all = state.files.get(&file)?.locked.values();
        let mut all = all.flat_map(|locked| locked.in_the_way(None, write, range));
        all.find_map(|held| {
            let owner = state.owners.get(&held.by)?;
            let holder = state
                .clients
                .get(&owner.client)?
                .holders
                .get(&owner.whose)?;
            let ours = user.is(owner.client, &owner.whose);
            (!ours && holder.over.is_none()).then(|| Held {
                client: owner.client,
                whose: Arc::clone(&owner.whose),
                ticket: Arc::clone(&holder.ticket),
            })
        })
    }

    /// At `at` the ticket of `held` counts no more.
    pub(crate) fn is_over(&self, held: &Held, at: u64) {
        let mut state = self.state();
        let client = state.clients.get_mut(&held.client);
        let holder = client.and_then(|client| client.holders.get_mut(&held.whose));
        // They may have shown another since.
        if let Some(holder) = holder.filter(|holder| Arc::ptr_eq(&holder.ticket, &held.ticket)) {
            holder.over.get_or_insert(at);
        }
    }

    /// Whether `user` could lock `range` for `owner`.
    ///
    /// # Errors
    /// Somebody else has a part of it.
    pub(crate) fn could_lock(
        &self,
        user: &User,
        file: CompositionId,
        owner: &[u8],
        write: bool,
        range: Range,
    ) -> Result<(), NoLock> {
        let state = self.state();
        let by = state.owner_called(user, file, owner);
        state.in_the_way((user, by), file, write, range).map(drop)
    }

    /// `range` is free, as far as the owner of `id` had it.
    ///
    /// # Errors
    /// There is no such lock, or no more, or it would be in more parts than somebody may
    /// have.
    pub(crate) fn unlock(
        &self,
        user: &User,
        file: CompositionId,
        id: &StateId,
        range: Range,
    ) -> Result<StateId, u32> {
        let client = user.client;
        let mut state = self.state();
        let by = state.owner(user, file, id)?;
        let locked = state.locked_by(client, file);
        if locked.is_some_and(|locked| locked.splits(by, range))
            && !state.may_lock_one_more(client, file, 0)
        {
            return Err(nfs4_status::NFS4ERR_SERVERFAULT);
        }
        state.ranges(client, file, |locked| locked.unlock(by, range));
        state.changed(by).ok_or(nfs4_status::NFS4ERR_BAD_STATEID)
    }

    /// `user` needs an owner of locks no more.
    ///
    /// # Errors
    /// They have none like that, or something is locked.
    pub(crate) fn free(&self, user: &User, id: &StateId) -> Result<(), u32> {
        let client = user.client;
        let mut state = self.state();
        let by = id.other();
        let ours = state.opens.get(&by);
        let ours = ours.is_some_and(|o| user.is(o.client, &o.whose));
        let file = state.owners.get(&by);
        let file = file.filter(|o| user.is(o.client, &o.whose));
        let file = file.map(|owner| owner.file);
        let locked = file.and_then(|file| state.locked_by(client, file));
        if ours || locked.is_some_and(|locked| locked.has(by)) {
            return Err(nfs4_status::NFS4ERR_LOCKS_HELD);
        }
        file.ok_or(nfs4_status::NFS4ERR_BAD_STATEID)?;
        state.forget_owners(client, HashSet::from([by]));
        Ok(())
    }
}

impl State {
    /// A client of `whose`, which has said something.
    fn client_of(&mut self, whose: &Arc<Whose>, id: u64) -> Result<&mut Client, u32> {
        let client = self.clients.get_mut(&id).filter(|c| c.whose == *whose);
        // Not `CLID_INUSE`, by which a Linux mount is over: this lets it start anew.
        let client = client.ok_or(nfs4_status::NFS4ERR_STALE_CLIENTID)?;
        client.seen = Instant::now();
        Ok(client)
    }

    /// The client `id` asked with a certificate of `key`. One that a machine makes itself has
    /// another key each time that it is renewed.
    fn has_key(&mut self, id: u64, key: Option<Key>) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        if client.name.0 == key {
            return;
        }
        let Some(theirs) = self.of.get_mut(&client.whose) else {
            return;
        };
        let name = (key, client.name.1.clone());
        let now = theirs.names.entry(name.clone()).or_default();
        if now.confirmed.is_some() {
            // The machine has begun anew with this key already.
            return;
        }
        now.confirmed = Some(id);
        let before = std::mem::replace(&mut client.name, name);
        if let Some(starts) = theirs.names.get_mut(&before) {
            starts.confirmed = None;
            if starts.new.is_none() {
                theirs.names.remove(&before);
            }
        }
    }

    /// Those who are gone are forgotten. It takes a look at everybody, so not each time.
    fn sweep(&mut self, now: Instant) {
        let swept = self
            .swept
            .is_some_and(|at| now.duration_since(at) < LEASE / 2);
        if swept {
            return;
        }
        self.swept = Some(now);
        let gone = |(id, c): (&u64, &Client)| {
            let gone = match c.confirmed {
                Some(_) => c.is_silent(now, FORGOTTEN),
                None => now.duration_since(c.seen) > LEASE,
            };
            gone.then_some(*id)
        };
        let gone: Vec<_> = self.clients.iter().filter_map(gone).collect();
        for client in gone {
            self.forget(client);
        }
    }

    /// If `whose` has all the clients that they may have, the oldest one goes that never had
    /// a session, or else the one that has been silent for longest.
    fn room_for_one_more(&mut self, whose: &Arc<Whose>, now: Instant) -> Result<(), u32> {
        let theirs = self.of.get(whose).map(|theirs| &theirs.clients);
        let Some(theirs) = theirs.filter(|theirs| theirs.len() >= MAX_CLIENTS) else {
            return Ok(());
        };
        let there = theirs
            .iter()
            .filter_map(|id| Some((id, self.clients.get(id)?)));
        let may_go = there.filter(|(_, c)| c.confirmed.is_none() || c.is_silent(now, LEASE));
        let first = may_go.min_by_key(|(_, c)| (c.confirmed.is_some(), c.seen));
        let Some(first) = first.map(|(id, _)| *id) else {
            tracing::warn!("NFS: somebody has too many clients; one more has to wait");
            return Err(nfs4_status::NFS4ERR_DELAY);
        };
        self.forget(first);
        Ok(())
    }

    fn forget(&mut self, client: u64) {
        let Some(there) = self.clients.get_mut(&client) else {
            return;
        };
        let opens = std::mem::take(&mut there.opens);
        let owners = std::mem::take(&mut there.owners);
        for session in there.sessions.clone() {
            self.end_session(client, &session);
        }
        self.forget_owners(client, owners);
        for open in opens {
            self.forget_open(open);
        }
        let Some(there) = self.clients.remove(&client) else {
            return;
        };
        let Some(theirs) = self.of.get_mut(&there.whose) else {
            return;
        };
        theirs.clients.remove(&client);
        if let Some(starts) = theirs.names.get_mut(&there.name) {
            let others = |id: &u64| *id != client;
            starts.confirmed = starts.confirmed.filter(others);
            starts.new = starts.new.filter(others);
            if starts.confirmed.or(starts.new).is_none() {
                theirs.names.remove(&there.name);
            }
        }
        if theirs.clients.is_empty() {
            self.of.remove(&there.whose);
        }
    }

    fn end_session(&mut self, client: u64, id: &SessionId) {
        if let Some(client) = self.clients.get_mut(&client) {
            client.sessions.retain(|session| session != id);
        }
        if let Some(session) = self.sessions.remove(id) {
            self.holds_less(client, session.slots.iter().map(Slot::weight).sum());
        }
    }

    fn slot(&mut self, turn: &Turn<'_>) -> Option<&mut Slot> {
        self.sessions
            .get_mut(&turn.session)?
            .slots
            .get_mut(turn.slot)
    }

    /// Those whose client this is.
    fn theirs(&mut self, client: u64) -> Option<&mut Theirs> {
        self.of.get_mut(&self.clients.get(&client)?.whose)
    }

    /// Count `more`, if somebody's clients may have it.
    fn holds_more(&mut self, client: u64, more: usize) -> bool {
        let theirs = self.theirs(client);
        let theirs = theirs.filter(|theirs| theirs.held.saturating_add(more) <= MAX_HELD);
        let Some(theirs) = theirs else {
            tracing::warn!("NFS: somebody's clients have too many files open or locked");
            return false;
        };
        theirs.held += more;
        true
    }

    fn holds_less(&mut self, client: u64, less: usize) {
        if let Some(theirs) = self.theirs(client) {
            theirs.held = theirs.held.saturating_sub(less);
        }
    }

    /// Whether `client` may lock one range more of `file`, for an owner that weighs `new`.
    fn may_lock_one_more(&mut self, client: u64, file: CompositionId, new: usize) -> bool {
        let ranges = self.locked_by(client, file).map_or(0, Locked::len);
        let held = self.theirs(client).map_or(usize::MAX, |theirs| theirs.held);
        let may = ranges < MAX_RANGES && held.saturating_add(new) < MAX_HELD;
        if !may {
            tracing::warn!(ranges, held, "NFS: somebody has too many locks");
        }
        may
    }

    /// What those whose client this is have locked of `file`.
    fn locked_by(&self, client: u64, file: CompositionId) -> Option<&Locked<Other>> {
        let whose = &self.clients.get(&client)?.whose;
        self.files.get(&file)?.locked.get(whose)
    }

    /// Change what they have locked, and count it.
    fn ranges(
        &mut self,
        client: u64,
        file: CompositionId,
        change: impl FnOnce(&mut Locked<Other>),
    ) {
        let Some(whose) = self.clients.get(&client).map(|c| c.whose.clone()) else {
            return;
        };
        let there = self.files.entry(file).or_default();
        let locked = there.locked.entry(whose.clone()).or_default();
        let before = locked.len();
        change(locked);
        let after = locked.len();
        if after == 0 {
            there.locked.remove(&whose);
        }
        if there.owners.is_empty() {
            self.files.remove(&file);
        }
        if let Some(theirs) = self.of.get_mut(&whose) {
            theirs.held = (theirs.held + after).saturating_sub(before);
        }
    }

    /// The open `id` of `user`, if it is as that one has it. When a program closes the file
    /// while another opens it, the client may not know yet that the second is served.
    fn open_now(&mut self, user: &User, id: &StateId) -> Result<&mut Open, u32> {
        let open = self.opens.get_mut(&id.other());
        let open = open.filter(|open| user.is(open.client, &open.whose));
        let open = open.ok_or(nfs4_status::NFS4ERR_BAD_STATEID)?;
        match id.changes() {
            // Zero is "as it is now" (RFC 8881 §8.2.2).
            0 => Ok(open),
            changes if changes == open.changes => Ok(open),
            changes if changes < open.changes => Err(nfs4_status::NFS4ERR_OLD_STATEID),
            _ => Err(nfs4_status::NFS4ERR_BAD_STATEID),
        }
    }

    fn forget_open(&mut self, id: Other) {
        let Some(open) = self.opens.remove(&id) else {
            return;
        };
        self.opened.remove(&open.key());
        self.holds_less(open.client, weight(open.owner.len()));
        if let Some(client) = self.clients.get_mut(&open.client) {
            client.opens.remove(&id);
        }
        self.forget_owners(open.client, open.owners);
    }

    /// Owners of locks of one client. All that they have of a file goes in one pass.
    fn forget_owners(&mut self, client: u64, gone: HashSet<Other>) {
        let mut files: HashMap<_, HashSet<_>> = HashMap::new();
        let mut held = 0;
        for by in gone {
            let Some(owner) = self.owners.remove(&by) else {
                continue;
            };
            held += weight(owner.name.len());
            if let Some(open) = self.opens.get_mut(&owner.open) {
                open.owners.remove(&by);
            }
            if let Some(client) = self.clients.get_mut(&client) {
                client.owners.remove(&by);
                if let Some(holder) = client.holders.get_mut(&owner.whose) {
                    holder.owners -= 1;
                    if holder.owners == 0 {
                        client.holders.remove(&owner.whose);
                    }
                }
            }
            if owner.lost {
                // There may be another one of its name.
                continue;
            }
            if let Some(file) = self.files.get_mut(&owner.file) {
                file.owners.remove(&owner.key());
            }
            files.entry(owner.file).or_default().insert(by);
        }
        self.holds_less(client, held);
        for (file, gone) in files {
            self.ranges(client, file, |locked| locked.forget(&gone));
        }
    }

    /// These have nothing of `file` any more, and somebody else may.
    fn lose(&mut self, file: CompositionId, gone: HashSet<Other>) {
        let mut each: HashMap<_, HashSet<_>> = HashMap::new();
        for by in gone {
            let Some(owner) = self.owners.get_mut(&by) else {
                continue;
            };
            owner.lost = true;
            let key = owner.key();
            each.entry(key.0).or_default().insert(by);
            if let Some(file) = self.files.get_mut(&file) {
                file.owners.remove(&key);
            }
        }
        for (client, gone) in each {
            tracing::info!("NFS: somebody's ticket is over, and their locks gave way");
            self.ranges(client, file, |locked| locked.forget(&gone));
        }
    }

    /// The owner that has the state `id`. How often it changed is not compared: a client
    /// that had no answer asks again with what it has, and asks for the same.
    fn owner(&self, user: &User, file: CompositionId, id: &StateId) -> Result<Other, u32> {
        let by = id.other();
        let owner = self.owners.get(&by);
        let owner = owner.filter(|o| user.is(o.client, &o.whose) && o.file == file);
        match owner {
            None => Err(nfs4_status::NFS4ERR_BAD_STATEID),
            Some(owner) if owner.lost => Err(nfs4_status::NFS4ERR_EXPIRED),
            Some(_) => Ok(by),
        }
    }

    fn owner_called(&self, user: &User, file: CompositionId, name: &[u8]) -> Option<Other> {
        let owners = &self.files.get(&file)?.owners;
        let whose = Arc::clone(&user.by.whose);
        owners.get(&(user.client, whose, name.to_vec())).copied()
    }

    /// Nothing is in the way of this lock but what these have, who are gone. The client that
    /// asks has just said something.
    fn in_the_way(
        &self,
        (asks, by): (&User, Option<Other>),
        file: CompositionId,
        write: bool,
        range: Range,
    ) -> Result<Gone, NoLock> {
        let now = Instant::now();
        let mut gone = Gone::default();
        let all = self.files.get(&file).into_iter();
        let all = all.flat_map(|file| file.locked.values());
        for held in all.flat_map(|locked| locked.in_the_way(by, write, range)) {
            let owner = self.owners.get(&held.by);
            let there = owner.and_then(|owner| Some((owner, self.clients.get(&owner.client)?)));
            let no = NoLock::Held(held.range, held.write);
            let (owner, client) = there.ok_or(no)?;
            let holder = client.holders.get(&owner.whose);
            if owner.client != asks.client && client.is_silent(now, LEASE) {
                gone.clients.insert(owner.client);
            } else if holder.is_some_and(|holder| holder.gives_way(asks.by.way.at)) {
                gone.owners.insert(held.by);
            } else {
                return Err(NoLock::Held(held.range, held.write));
            }
        }
        Ok(gone)
    }

    fn changed(&mut self, by: Other) -> Option<StateId> {
        let owner = self.owners.get_mut(&by)?;
        owner.changes = after(owner.changes);
        Some(StateId::of(by, owner.changes))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use kiseki_common::ids::OrgId;
    use kiseki_common::rights::{Groups, Identity, Requester};

    use super::*;

    fn whose(tenant: u128) -> By {
        let who = Requester::unidentified(OrgId(uuid::Uuid::from_u128(tenant)));
        By::new(who.whose(), Way::default())
    }

    fn with_session(of: &SessionManager, by: &By, name: &[u8]) -> (User, SessionId) {
        let (client, _) = of.client(by, name, [1; 8]).unwrap();
        let session = of.create_session(by, client, 1).unwrap();
        (User::new(client, by.clone()), session)
    }

    /// The call `number` in a slot, the same each time.
    fn call(session: SessionId, slot: u32, number: u32) -> Call {
        Call {
            session,
            slot,
            number,
            keep: true,
            digest: digest(b"a call"),
        }
    }

    fn file(number: u8) -> (FileHandle, CompositionId) {
        let id = CompositionId(uuid::Uuid::from_u128(u128::from(number)));
        ([number; 32], id)
    }

    /// A call that is still being done is not begun a second time, and it is over also if
    /// nobody waits for its answer.
    #[test]
    fn a_slot_has_one_call() {
        let of = SessionManager::new();
        let (client, session) = with_session(&of, &whose(1), b"a");
        let begin = |slot, number| of.begin(&whose(1), &call(session, slot, number));
        let Ok(Begun::New(turn)) = begin(0, 1) else {
            panic!("a new call");
        };
        assert_eq!(turn.user.client, client.client);
        for number in [1, 2] {
            assert_eq!(begin(0, number).err(), Some(nfs4_status::NFS4ERR_DELAY));
        }
        assert!(matches!(begin(1, 1), Ok(Begun::New(_))));
        turn.answered(b"done");
        assert!(matches!(begin(0, 1), Ok(Begun::Before(answer)) if answer == b"done"));
        drop(begin(0, 2).unwrap());
        assert!(matches!(begin(0, 2), Ok(Begun::Forgotten)));
        // What is too long is not kept.
        let Ok(Begun::New(turn)) = begin(0, 3) else {
            panic!("a new call");
        };
        turn.answered(&[0; MAX_KEPT + 1]);
        assert!(matches!(begin(0, 3), Ok(Begun::Forgotten)));
    }

    #[tokio::test(start_paused = true)]
    async fn somebody_has_so_many_clients() {
        let of = SessionManager::new();
        let ours = whose(1);
        let names: Vec<_> = (0..u8::try_from(MAX_CLIENTS).unwrap()).collect();
        for name in &names {
            with_session(&of, &ours, &[*name]);
        }
        let more = of.client(&ours, b"more", [1; 8]);
        assert_eq!(more, Err(nfs4_status::NFS4ERR_DELAY));
        // Somebody else has as many.
        with_session(&of, &whose(2), b"more");
        // The one that has been silent for longest makes way, once its lease is over.
        tokio::time::advance(LEASE / 2).await;
        for name in &names[1..] {
            assert!(of.client(&ours, &[*name], [1; 8]).unwrap().1.is_some());
        }
        tokio::time::advance(LEASE / 2 + Duration::from_secs(1)).await;
        with_session(&of, &ours, b"more");
        for name in &names[1..] {
            assert!(of.client(&ours, &[*name], [1; 8]).unwrap().1.is_some());
        }
        let more = of.client(&ours, &[0], [1; 8]);
        assert_eq!(more, Err(nfs4_status::NFS4ERR_DELAY));
    }

    #[test]
    fn a_client_has_so_many_sessions() {
        let of = SessionManager::new();
        let (client, first) = with_session(&of, &whose(1), b"a");
        let last = u32::try_from(MAX_SESSIONS).unwrap();
        for number in 2..=last {
            of.create_session(&whose(1), client.client, number).unwrap();
        }
        assert!(of.bind(&whose(1), &first));
        // One that had no answer asks again, and has no more of them for it.
        let again = || of.create_session(&whose(1), client.client, last).unwrap();
        assert_eq!(again(), again());
        assert!(of.bind(&whose(1), &first));
        assert_eq!(
            of.client(&whose(1), b"a", [1; 8]),
            Ok((client.client, Some(last + 1)))
        );
        let last = of
            .create_session(&whose(1), client.client, last + 1)
            .unwrap();
        assert!(!of.bind(&whose(1), &first));
        assert!(of.bind(&whose(1), &last));
    }

    /// A client that never made a session is forgotten after its lease, any other after a
    /// day of silence.
    #[tokio::test(start_paused = true)]
    async fn a_silent_client_is_forgotten() {
        let of = SessionManager::new();
        let (unconfirmed, _) = of.client(&whose(1), b"a", [1; 8]).unwrap();
        let (_, session) = with_session(&of, &whose(1), b"b");
        tokio::time::advance(LEASE + Duration::from_secs(1)).await;
        of.client(&whose(1), b"c", [1; 8]).unwrap();
        let gone = of.create_session(&whose(1), unconfirmed, 1);
        assert_eq!(gone, Err(nfs4_status::NFS4ERR_STALE_CLIENTID));
        assert!(of.bind(&whose(1), &session));
        tokio::time::advance(FORGOTTEN + Duration::from_secs(1)).await;
        of.client(&whose(1), b"d", [1; 8]).unwrap();
        assert!(!of.bind(&whose(1), &session));
    }

    /// A new machine gets in however many others only say their names, and so does a machine
    /// that starts again when there are too many.
    #[tokio::test(start_paused = true)]
    async fn who_only_says_a_name_keeps_nobody_out() {
        let of = SessionManager::new();
        let ours = whose(1);
        let (ours_before, _) = with_session(&of, &ours, b"a");
        let mut again = HashSet::new();
        for name in 0..100 {
            of.client(&ours, &[name], [1; 8]).unwrap();
            // Again and again: that keeps none of them.
            again.insert(of.client(&ours, &[0], [1; 8]).unwrap().0);
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        assert!(again.len() > 1);
        assert!(of.state().clients.len() <= MAX_CLIENTS);
        assert!(of.client(&ours, b"a", [1; 8]).unwrap().1.is_some());
        for name in 0..u8::try_from(MAX_CLIENTS).unwrap() - 1 {
            with_session(&of, &ours, &[name]);
        }
        let more = of.client(&ours, b"more", [1; 8]);
        assert_eq!(more, Err(nfs4_status::NFS4ERR_DELAY));
        for start in [2, 3] {
            let (next, confirmed) = of.client(&ours, b"a", [start; 8]).unwrap();
            assert_eq!(confirmed, None);
            assert_ne!(next, ours_before.client);
        }
        assert!(of.state().clients.len() <= MAX_CLIENTS + 1);
        let (next, _) = of.client(&ours, b"a", [3; 8]).unwrap();
        of.create_session(&ours, next, 1).unwrap();
        assert!(!of.state().clients.contains_key(&ours_before.client));
        assert_eq!(of.state().clients.len(), MAX_CLIENTS);
    }

    impl SessionManager {
        fn owner_named(&self, user: &User, file: CompositionId, name: &[u8]) -> Option<Other> {
            self.state().owner_called(user, file, name)
        }
    }

    fn range(at: u64) -> Range {
        Range::of(at, 1).unwrap()
    }

    fn held(of: &SessionManager, tenant: u128) -> usize {
        let state = of.state();
        state
            .of
            .get(&whose(tenant).whose)
            .map_or(0, |theirs| theirs.held)
    }

    /// `owner` locks something of file 0, which `open` is.
    fn lock(
        of: &SessionManager,
        user: &User,
        (open, owner): (StateId, &[u8]),
        write: bool,
        range: Range,
    ) -> Result<StateId, NoLock> {
        let (handle, id) = file(0);
        let owner = owner.to_vec();
        of.lock(
            user,
            (&handle, id),
            Locker::Open { open, owner },
            write,
            range,
        )
    }

    const FULL: u32 = nfs4_status::NFS4ERR_SERVERFAULT;

    /// What somebody has open and locked is counted, and given back with it.
    #[test]
    fn somebody_holds_so_much() {
        let of = SessionManager::new();
        let (a, session) = with_session(&of, &whose(1), b"a");
        let (b, _) = with_session(&of, &whose(1), b"b");
        let (other, _) = with_session(&of, &whose(2), b"a");
        let mut opens = Vec::new();
        for number in 0..u8::try_from(MAX_HELD).unwrap() - 2 {
            opens.push(of.open_file(&a, b"o", file(number).0).unwrap());
        }
        // An owner and its range.
        let x = lock(&of, &a, (opens[0], b"x"), false, range(0)).unwrap();
        assert_eq!(held(&of, 1), MAX_HELD);
        for owner in [b"x", b"y"] {
            let more = lock(&of, &a, (opens[0], owner), false, range(5));
            assert_eq!(more, Err(NoLock::Status(FULL)));
        }
        let (handle, id) = file(0);
        assert_eq!(of.open_file(&b, b"o", handle), Err(FULL));
        // What is there can be opened again, and somebody else has nothing of this.
        of.open_file(&a, b"o", file(1).0).unwrap();
        of.open_file(&other, b"o", handle).unwrap();
        assert_eq!(held(&of, 2), 1);
        // An answer is not kept then.
        let begin = |number| of.begin(&whose(1), &call(session, 0, number));
        for (number, kept) in [(1, false), (2, true), (3, true)] {
            let Ok(Begun::New(turn)) = begin(number) else {
                panic!("a new call");
            };
            turn.answered(b"done");
            assert_eq!(matches!(begin(number), Ok(Begun::Before(_))), kept);
            if number == 1 {
                of.unlock(&a, id, &x, range(0)).unwrap();
                assert_eq!(held(&of, 1), MAX_HELD - 1);
            }
        }
        assert_eq!(held(&of, 1), MAX_HELD);
        assert!(of.destroy_session(&whose(1), &session));
        of.free(&a, &x).unwrap();
        assert_eq!(held(&of, 1), MAX_HELD - 2);
        lock(&of, &a, (opens[0], b"x"), false, range(0)).unwrap();
        of.close_file(&a, &opens[0]).unwrap();
        assert_eq!(held(&of, 1), MAX_HELD - 3);
        // A long name weighs more.
        of.open_file(&b, &[b'n'; 256], handle).unwrap();
        assert_eq!(held(&of, 1), MAX_HELD);
        // The client starts again.
        let (next, _) = of.client(&whose(1), b"a", [2; 8]).unwrap();
        of.create_session(&whose(1), next, 1).unwrap();
        assert_eq!(held(&of, 1), 3);
        let state = of.state();
        assert_eq!((state.opens.len(), state.opened.len()), (2, 2));
        assert!(state.owners.is_empty() && state.files.is_empty());
    }

    /// Also if a range is unlocked in the middle of another, and nobody has less for what
    /// somebody else has locked.
    #[test]
    fn somebody_locks_so_many_ranges_of_a_file() {
        let of = SessionManager::new();
        let (a, _) = with_session(&of, &whose(1), b"a");
        let (b, _) = with_session(&of, &whose(2), b"b");
        let (handle, id) = file(0);
        let ours = of.open_file(&a, b"o", handle).unwrap();
        let theirs = of.open_file(&b, b"o", handle).unwrap();
        let all = Range::of(0, u64::MAX).unwrap();
        let x = lock(&of, &a, (ours, b"x"), false, all).unwrap();
        for part in 1..u64::try_from(MAX_RANGES).unwrap() {
            of.unlock(&a, id, &x, range(2 * part)).unwrap();
        }
        assert_eq!(held(&of, 1), 2 + MAX_RANGES);
        assert_eq!(of.unlock(&a, id, &x, range(100)), Err(FULL));
        let more = lock(&of, &a, (ours, b"y"), false, range(0));
        assert_eq!(more, Err(NoLock::Status(FULL)));
        lock(&of, &b, (theirs, b"x"), false, range(0)).unwrap();
        // What makes no more of them is done.
        of.unlock(&a, id, &x, range(0)).unwrap();
        of.unlock(&a, id, &x, all).unwrap();
        assert_eq!(held(&of, 1), 2);
        lock(&of, &b, (theirs, b"x"), true, all).unwrap();
    }

    /// Who is silent keeps its locks while its own call is done, and for a lease after that.
    #[tokio::test(start_paused = true)]
    async fn a_lease_lasts_as_long_as_a_call() {
        let of = SessionManager::new();
        let (a, session) = with_session(&of, &whose(1), b"a");
        let (b, _) = with_session(&of, &whose(1), b"b");
        let handle = file(0).0;
        let [ours, theirs] = [&a, &b].map(|c| of.open_file(c, b"o", handle).unwrap());
        lock(&of, &a, (ours, b"x"), true, range(0)).unwrap();
        let wants = || lock(&of, &b, (theirs, b"x"), true, range(0));
        let Ok(Begun::New(turn)) = of.begin(&whose(1), &call(session, 0, 1)) else {
            panic!("a new call");
        };
        tokio::time::advance(LEASE * 3).await;
        assert_eq!(wants(), Err(NoLock::Held(range(0), true)));
        drop(turn);
        tokio::time::advance(LEASE).await;
        assert_eq!(wants(), Err(NoLock::Held(range(0), true)));
        // A call that is refused does not count.
        assert!(of.begin(&whose(1), &call(session, 0, 7)).is_err());
        assert!(of.begin(&whose(1), &call(session, 99, 1)).is_err());
        tokio::time::advance(Duration::from_millis(1)).await;
        wants().unwrap();
        assert_eq!(held(&of, 1), 3);
    }

    /// Who asks for a session again has the same one, unless it was ended since.
    #[test]
    fn a_session_is_made_once() {
        let of = SessionManager::new();
        let (client, first) = with_session(&of, &whose(1), b"a");
        let again = || of.create_session(&whose(1), client.client, 1).unwrap();
        assert_eq!(again(), first);
        assert!(of.destroy_session(&whose(1), &first));
        let next = again();
        assert_ne!(next, first);
        assert!(of.bind(&whose(1), &next));
    }

    /// A client that comes back with a new session is there again.
    #[tokio::test(start_paused = true)]
    async fn a_new_session_begins_a_lease() {
        let of = SessionManager::new();
        let [a, b] = [b"a", b"b"].map(|name| with_session(&of, &whose(1), name).0);
        let opens = [&a, &b].map(|c| of.open_file(c, b"o", file(0).0).unwrap());
        lock(&of, &a, (opens[0], b"x"), true, range(0)).unwrap();
        tokio::time::advance(LEASE).await;
        of.create_session(&whose(1), a.client, 2).unwrap();
        tokio::time::advance(LEASE).await;
        let wants = || lock(&of, &b, (opens[1], b"x"), true, range(0));
        assert_eq!(wants(), Err(NoLock::Held(range(0), true)));
        tokio::time::advance(Duration::from_millis(1)).await;
        wants().unwrap();
    }

    /// Nobody loses a lock to a request that is refused for another one's.
    #[tokio::test(start_paused = true)]
    async fn who_is_silent_loses_nothing_for_nothing() {
        let of = SessionManager::new();
        let clients = [b"a", b"b", b"c"].map(|name| with_session(&of, &whose(1), name).0);
        let opens = clients
            .each_ref()
            .map(|c| of.open_file(c, b"o", file(0).0).unwrap());
        let [a, b, c] = clients;
        lock(&of, &a, (opens[0], b"x"), true, range(0)).unwrap();
        tokio::time::advance(LEASE + Duration::from_secs(1)).await;
        lock(&of, &b, (opens[1], b"x"), true, range(1)).unwrap();
        assert!(of.client(&whose(1), b"b", [1; 8]).is_ok());
        let both = Range::of(0, 2).unwrap();
        let got = lock(&of, &c, (opens[2], b"x"), true, both);
        assert_eq!(got, Err(NoLock::Held(range(1), true)));
        of.could_lock(&c, file(0).1, b"x", true, range(0)).unwrap();
        of.knows(&a, &opens[0]).unwrap();
        lock(&of, &c, (opens[2], b"x"), true, range(0)).unwrap();
        assert!(of.knows(&a, &opens[0]).is_err());
    }

    /// Somebody whom their ticket names, until `until`.
    fn with_ticket(name: &str, until: u64, on: &Arc<Bound>) -> By {
        let who = Identity {
            issuer: "https://login.example".into(),
            subject: name.into(),
            groups: Groups::Unknown,
        };
        let ticket = Ticket {
            who: who.clone(),
            key: 1,
            epoch: 0,
            until,
            digest: [0; 32],
        };
        let way = Way {
            shown: ShownAs::Certificate,
            bound: Some(Arc::clone(on)),
            ticket: Some(Arc::new(ticket)),
            at: 0,
            ..Way::default()
        };
        let tenant = OrgId(uuid::Uuid::from_u128(1));
        By::new(Requester::identified(tenant, who).whose(), way)
    }

    fn at(mut by: By, at: u64) -> By {
        by.way.at = at;
        by
    }

    const NOT_BOUND: Option<u32> = Some(nfs4_status::NFS4ERR_CONN_NOT_BOUND_TO_SESSION);

    /// The users of a machine use the session that it made, on its connections.
    #[test]
    fn a_session_is_for_all_on_its_connections() {
        let of = SessionManager::new();
        let (one, two) = (Arc::default(), Arc::default());
        let machine = |on| with_ticket("host", 100, on);
        let alice = |on| with_ticket("alice", 100, on);
        let (client, session) = with_session(&of, &machine(&one), b"a");
        let first = of.begin(&alice(&one), &call(session, 0, 1));
        let Ok(Begun::New(turn)) = first else {
            panic!("a new call");
        };
        assert_eq!(turn.user.client, client.client);
        // The connection is gone, and she sends it again on another one.
        let again = |on| of.begin(&alice(on), &call(session, 0, 1));
        assert_eq!(again(&two).err(), Some(nfs4_status::NFS4ERR_DELAY));
        turn.answered(b"done");
        assert!(matches!(again(&two), Ok(Begun::Before(answer)) if answer == b"done"));
        // Whatever else is asked there has to wait until the machine was there.
        let bob = |on| with_ticket("bob", 100, on);
        let refused = |by: &By, slot, number| of.begin(by, &call(session, slot, number)).err();
        for (slot, number) in [(0, 2), (0, 9), (1, 1), (99, 1)] {
            assert_eq!(refused(&alice(&two), slot, number), NOT_BOUND);
        }
        assert_eq!(refused(&bob(&two), 0, 1), NOT_BOUND);
        // She cannot say that it was.
        assert!(!of.bind(&alice(&two), &session));
        assert!(of.bind(&machine(&two), &session));
        assert!(matches!(
            of.begin(&alice(&two), &call(session, 0, 2)),
            Ok(Begun::New(_))
        ));
        // It is also enough that the machine asks for something.
        let three = Arc::default();
        assert_eq!(refused(&bob(&three), 1, 1), NOT_BOUND);
        drop(of.begin(&machine(&three), &call(session, 1, 1)).unwrap());
        drop(of.begin(&bob(&three), &call(session, 1, 2)).unwrap());
        // On a connection that has an identity itself there is nobody else.
        let mut alone = bob(&three);
        alone.way.bound = None;
        let no = Some(nfs4_status::NFS4ERR_BADSESSION);
        assert_eq!(refused(&alone, 1, 3), no);
        assert_eq!(
            refused(&bob(&three), 9, 1),
            Some(nfs4_status::NFS4ERR_BADSLOT)
        );
        assert!(!of.destroy_session(&bob(&three), &session));
        assert!(of.destroy_session(&machine(&three), &session));
        assert_eq!(refused(&bob(&three), 1, 3), no);
    }

    /// A connection is bound to the latest of its sessions.
    #[test]
    fn a_connection_is_bound_to_so_many_sessions() {
        let of = SessionManager::new();
        let on = Arc::default();
        let machine = with_ticket("host", 100, &on);
        let names = 0..=u8::try_from(MAX_BOUND).unwrap();
        let made = |name| {
            // Of so many clients as somebody may have, the machine has one.
            let machine = with_ticket(&format!("host{name}"), 100, &on);
            with_session(&of, &machine, b"a").1
        };
        let sessions: Vec<_> = names.map(made).collect();
        assert_eq!(on.all().len(), MAX_BOUND);
        let begin = |session| of.begin(&machine, &call(session, 0, 1)).err();
        assert_eq!(begin(sessions[0]), NOT_BOUND);
        assert_eq!(begin(sessions[1]), None);
        assert_eq!(begin(sessions[MAX_BOUND]), None);
    }

    /// Nobody takes the answer to one call for that to another, or hears another one's.
    #[test]
    fn another_call_with_the_same_number_has_no_answer() {
        let of = SessionManager::new();
        let on = Arc::default();
        let machine = with_ticket("host", 100, &on);
        let (_, session) = with_session(&of, &machine, b"a");
        let Ok(Begun::New(turn)) = of.begin(&machine, &call(session, 0, 1)) else {
            panic!("a new call");
        };
        let mut other = call(session, 0, 1);
        other.digest = digest(b"b call");
        let refused = Some(nfs4_status::NFS4ERR_SEQ_FALSE_RETRY);
        assert_eq!(of.begin(&machine, &other).err(), refused);
        turn.answered(b"done");
        assert_eq!(of.begin(&machine, &other).err(), refused);
        let alice = with_ticket("alice", 100, &on);
        let hers = of.begin(&alice, &call(session, 0, 1));
        assert_eq!(hers.err(), refused);
        assert!(matches!(
            of.begin(&machine, &call(session, 0, 1)),
            Ok(Begun::Before(_))
        ));
    }

    /// What one user of a machine has is not there for another one.
    #[test]
    fn each_user_has_their_own() {
        let of = SessionManager::new();
        let on = Arc::default();
        let (host, _) = with_session(&of, &with_ticket("host", 100, &on), b"a");
        let [alice, bob] =
            ["alice", "bob"].map(|name| User::new(host.client, with_ticket(name, 100, &on)));
        let (handle, id) = file(0);
        let hers = of.open_file(&alice, b"o", handle).unwrap();
        let his = of.open_file(&bob, b"o", handle).unwrap();
        assert_ne!(hers.other(), his.other());
        assert_eq!(his.changes(), 1);
        let no = nfs4_status::NFS4ERR_BAD_STATEID;
        assert_eq!(of.close_file(&bob, &hers), Err(no));
        assert_eq!(of.downgrade(&bob, &hers), Err(no));
        assert_eq!(of.knows(&bob, &hers), Err(no));
        assert_eq!(of.free(&bob, &hers), Err(no));
        let refused = lock(&of, &bob, (hers, b"x"), true, range(0));
        assert_eq!(refused, Err(NoLock::Status(no)));
        let locked = lock(&of, &alice, (hers, b"x"), true, range(0)).unwrap();
        // An owner of the same name is somebody else.
        let held = || Err(NoLock::Held(range(0), true));
        assert_eq!(lock(&of, &bob, (his, b"x"), true, range(0)), held());
        assert_eq!(
            of.could_lock(&bob, id, b"x", true, range(0)),
            held().map(drop)
        );
        assert_eq!(of.unlock(&bob, id, &locked, range(0)), Err(no));
        assert_eq!(of.free(&bob, &locked), Err(no));
        assert_eq!(of.knows(&bob, &locked), Err(no));
        let more = |user| of.lock(user, (&handle, id), Locker::Lock(locked), true, range(1));
        assert_eq!(more(&bob), Err(NoLock::Status(no)));
        assert!(more(&alice).is_ok());
        of.unlock(&alice, id, &locked, range(0)).unwrap();
        lock(&of, &bob, (his, b"x"), true, range(0)).unwrap();
        // The machine's end is theirs.
        let (next, _) = of.client(&host.by, b"a", [2; 8]).unwrap();
        of.create_session(&host.by, next, 1).unwrap();
        let state = of.state();
        assert!(state.opens.is_empty() && state.owners.is_empty() && state.files.is_empty());
    }

    const GRACE: u64 = 90;

    /// A client cannot give a lock back without a ticket, so it gives way.
    #[test]
    fn a_lock_gives_way_after_its_ticket() {
        let of = SessionManager::new();
        let on = Arc::default();
        let (host, session) = with_session(&of, &with_ticket("host", 9999, &on), b"a");
        let user = |by| User::new(host.client, by);
        let alice = |until| user(with_ticket("alice", until, &on));
        let bob = |now| user(at(with_ticket("bob", 9999, &on), now));
        let (handle, id) = file(0);
        let hers = of.open_file(&alice(100), b"o", handle).unwrap();
        let his = of.open_file(&bob(0), b"o", handle).unwrap();
        let locked = lock(&of, &alice(100), (hers, b"x"), true, range(0)).unwrap();
        let other = lock(&of, &alice(100), (hers, b"y"), true, range(5)).unwrap();
        let wants = |now| lock(&of, &bob(now), (his, b"x"), true, range(0));
        let held = Err(NoLock::Held(range(0), true));
        assert_eq!(wants(100 + GRACE - 1), held);
        // She shows a new ticket, and an older one that lasts less long after it.
        for (number, until) in [(1, 200), (2, 150)] {
            let by = with_ticket("alice", until, &on);
            drop(of.begin(&by, &call(session, 0, number)).unwrap());
        }
        assert_eq!(wants(200 + GRACE - 1), held);
        assert_eq!(
            of.could_lock(&bob(200 + GRACE), id, b"x", true, range(0)),
            Ok(())
        );
        assert!(!of.is_lost(&locked));
        // Only what is in the way goes, and who had it hears it.
        let taken = wants(200 + GRACE).unwrap();
        let over = nfs4_status::NFS4ERR_EXPIRED;
        assert!(of.is_lost(&locked) && !of.is_lost(&other) && !of.is_lost(&taken));
        assert!(!of.is_lost(&hers));
        assert_eq!(of.knows(&alice(900), &locked), Err(over));
        assert_eq!(of.knows(&alice(900), &other), Ok(()));
        assert_eq!(of.unlock(&alice(900), id, &locked, range(0)), Err(over));
        let more = Locker::Lock(locked);
        let more = of.lock(&alice(900), (&handle, id), more, true, range(9));
        assert_eq!(more, Err(NoLock::Status(over)));
        // The same owner begins anew, and what is left of the old one goes by itself.
        of.unlock(&bob(0), id, &taken, range(0)).unwrap();
        let anew = lock(&of, &alice(900), (hers, b"x"), true, range(0)).unwrap();
        assert_ne!(anew.other(), locked.other());
        of.free(&alice(900), &locked).unwrap();
        assert!(!of.is_lost(&locked));
        assert_eq!(
            of.could_lock(&bob(0), id, b"x", true, range(0)),
            held.map(drop)
        );
        let again = of.owner_named(&alice(900), id, b"x");
        assert_eq!(again, Some(anew.other()));
        of.close_file(&alice(900), &hers).unwrap();
        of.close_file(&bob(0), &his).unwrap();
        assert_eq!(of.state().clients[&host.client].holders.len(), 0);
        assert!(of.state().files.is_empty() && of.state().owners.is_empty());
        let theirs = &of.state().of[&host.by.whose].held;
        assert_eq!(*theirs, 0);
    }

    /// A ticket can stop counting before its time.
    #[test]
    fn a_lock_gives_way_after_its_ticket_was_refused() {
        let of = SessionManager::new();
        let on = Arc::default();
        let (host, session) = with_session(&of, &with_ticket("host", 9999, &on), b"a");
        let user = |by| User::new(host.client, by);
        let alice = with_ticket("alice", 5000, &on);
        let bob = |now| user(at(with_ticket("bob", 9999, &on), now));
        let (handle, id) = file(0);
        let hers = of.open_file(&user(alice.clone()), b"o", handle).unwrap();
        let his = of.open_file(&bob(0), b"o", handle).unwrap();
        lock(&of, &user(alice), (hers, b"x"), true, range(0)).unwrap();
        let wants = |now| lock(&of, &bob(now), (his, b"x"), true, range(0));
        let doubt = || of.ticket_in_the_way(&bob(0), id, true, range(0));
        assert!(of.ticket_in_the_way(&bob(0), id, true, range(1)).is_none());
        let first = doubt().unwrap();
        of.is_over(&first, 1000);
        // Once it is known nobody asks again, and it does not begin anew.
        assert!(doubt().is_none());
        of.is_over(&first, 1050);
        assert!(wants(1000 + GRACE - 1).is_err());
        let could = |now| of.could_lock(&bob(now), id, b"x", true, range(0));
        assert!(could(1000 + GRACE - 1).is_err());
        could(1000 + GRACE).unwrap();
        // She logs in again, for less time than before.
        let by = with_ticket("alice", 3000, &on);
        drop(of.begin(&by, &call(session, 0, 1)).unwrap());
        assert!(wants(1000 + GRACE).is_err());
        // What was found out of the first one is not said of this one.
        of.is_over(&first, 1100);
        assert!(wants(1100 + GRACE).is_err());
        of.is_over(&doubt().unwrap(), 1200);
        wants(1200 + GRACE).unwrap();
        // Nobody asks about their own.
        assert!(doubt().is_none());
    }

    /// Several who read may be in the way of one who writes, and all of them have to go.
    #[test]
    fn all_locks_in_the_way_give_way_or_none() {
        let of = SessionManager::new();
        let on = Arc::default();
        let (host, _) = with_session(&of, &with_ticket("host", 9999, &on), b"a");
        let (handle, _) = file(0);
        let user =
            |name, until, now| User::new(host.client, at(with_ticket(name, until, &on), now));
        let mut locks = Vec::new();
        for (name, until) in [("alice", 100), ("bob", 200)] {
            let by = user(name, until, 0);
            let open = of.open_file(&by, b"o", handle).unwrap();
            locks.push(lock(&of, &by, (open, b"x"), false, range(0)).unwrap());
        }
        let carols = of.open_file(&user("carol", 9999, 0), b"o", handle).unwrap();
        let wants = |now| {
            lock(
                &of,
                &user("carol", 9999, now),
                (carols, b"x"),
                true,
                range(0),
            )
        };
        assert!(wants(100 + GRACE).is_err());
        assert!(!of.is_lost(&locks[0]));
        wants(200 + GRACE).unwrap();
        assert!(locks.iter().all(|id| of.is_lost(id)));
    }

    /// A machine without an identity cannot begin another one's client anew by its name. It is
    /// the same one if it goes on with a new certificate.
    #[test]
    fn a_name_is_of_one_certificate() {
        let machine = |key: u8| {
            let mut by = whose(1);
            by.way.key = Some([key; 32]);
            by
        };
        let names = |of: &SessionManager| -> usize {
            let state = of.state();
            state.of.values().map(|theirs| theirs.names.len()).sum()
        };
        // A machine that renews its certificate each hour does not fill the tenant's names.
        let of = SessionManager::new();
        let (_, session) = with_session(&of, &machine(1), b"a");
        for number in 1..5 {
            let by = machine(1 + u8::try_from(number).unwrap());
            drop(of.begin(&by, &call(session, 0, number)).unwrap());
        }
        assert_eq!(names(&of), 1);

        let of = SessionManager::new();
        let (ours, session) = with_session(&of, &machine(1), b"a");
        let (theirs, _) = with_session(&of, &machine(2), b"a");
        assert_ne!(ours.client, theirs.client);
        let there = |by: &By, start| of.client(by, b"a", [start; 8]).unwrap();
        assert_eq!(there(&machine(1), 1), (ours.client, Some(2)));
        assert_eq!(there(&machine(2), 1), (theirs.client, Some(2)));
        // It has begun anew, and has no session yet, when its certificate is renewed.
        let (new, _) = there(&machine(1), 2);
        let mut number = 0;
        let mut goes_on = |key| {
            number += 1;
            drop(of.begin(&machine(key), &call(session, 0, number)).unwrap());
        };
        goes_on(3);
        assert_eq!(there(&machine(3), 1), (ours.client, Some(2)));
        assert_eq!(there(&machine(1), 2), (new, None));
        assert_ne!(there(&machine(1), 1).0, ours.client);
        // One that has a client of this name already stays two.
        goes_on(2);
        assert_eq!(there(&machine(2), 1), (theirs.client, Some(2)));
        assert_eq!(there(&machine(3), 1), (ours.client, Some(2)));
        for client in [ours.client, theirs.client] {
            of.state().forget(client);
        }
        assert_eq!(names(&of), 1);
    }
}
