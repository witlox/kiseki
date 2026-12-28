//! What an `NFSv4` server remembers of its clients: their sessions, the files that they
//! have open and the ranges that they have locked (RFC 8881 §8, §9).
//!
//! Everything belongs to a client, and a client to whoever made it (ADR-059 D3): for
//! anybody else it is not there. It is kept in the memory of this node only, so a client
//! that comes to another node, or back after a restart, starts anew.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use kiseki_common::ids::CompositionId;
use kiseki_common::locks::LockOrDie;
use kiseki_common::rights::Whose;
use tokio::time::Instant;

use crate::nfs4_server::nfs4_status;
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

struct Client {
    whose: Whose,
    /// What the client calls itself, and which start of it this is.
    name: Vec<u8>,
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
    names: HashMap<Vec<u8>, Starts>,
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
    pub(crate) client: u64,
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
        if let Some(client) = state.clients.get_mut(&self.client) {
            client.calls -= 1;
            client.seen = Instant::now();
        }
    }
}

/// A file that a client has open for one of its owners. To open it again for that one
/// changes this and makes no other (RFC 8881 §9.10): the client counts how often.
struct Open {
    client: u64,
    owner: Vec<u8>,
    file: FileHandle,
    changes: u32,
    /// Who locked something through it.
    owners: HashSet<Other>,
}

impl Open {
    fn key(&self) -> (u64, Vec<u8>, FileHandle) {
        (self.client, self.owner.clone(), self.file)
    }
}

/// Who holds locks of one file.
struct LockOwner {
    client: u64,
    name: Vec<u8>,
    file: CompositionId,
    /// The open that the first lock was asked for with: they end together.
    open: Other,
    changes: u32,
}

#[derive(Default)]
struct File {
    locked: HashMap<Whose, Locked<Other>>,
    /// By client and name.
    owners: HashMap<(u64, Vec<u8>), Other>,
}

#[derive(Default)]
struct State {
    clients: HashMap<u64, Client>,
    of: HashMap<Whose, Theirs>,
    /// When it was last looked who is gone.
    swept: Option<Instant>,
    sessions: HashMap<SessionId, Session>,
    opens: HashMap<Other, Open>,
    /// Which open is whose, and of what.
    opened: HashMap<(u64, Vec<u8>, FileHandle), Other>,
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

/// Why there is no lock.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoLock {
    /// Somebody has this range, exclusively or not.
    Held(Range, bool),
    /// An `NFS4ERR`.
    Status(u32),
}

/// What the server remembers of all clients of one listener.
#[derive(Default)]
pub struct SessionManager(Mutex<State>);

/// The next number of a state that changed. Zero means "the latest" on the wire.
fn after(changes: u32) -> u32 {
    changes.checked_add(1).unwrap_or(1)
}

fn random<const N: usize>() -> [u8; N] {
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
        whose: &Whose,
        name: &[u8],
        start: [u8; 8],
    ) -> Result<(u64, Option<u32>), u32> {
        let mut state = self.state();
        let now = Instant::now();
        state.sweep(now);
        let starts = state.of.get(whose).and_then(|t| t.names.get(name));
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
            whose: whose.clone(),
            name: name.to_vec(),
            start,
            seen: now,
            calls: 0,
            confirmed: None,
            sessions: Vec::new(),
            opens: HashSet::new(),
            owners: HashSet::new(),
        };
        state.clients.insert(id, client);
        let theirs = state.of.entry(whose.clone()).or_default();
        theirs.clients.insert(id);
        theirs.names.entry(name.to_vec()).or_default().new = Some(id);
        Ok((id, None))
    }

    /// The session of `client` that it asks for by `number`. If it had no answer and asks
    /// again, that is the same one.
    ///
    /// # Errors
    /// `whose` has no such client.
    pub(crate) fn create_session(
        &self,
        whose: &Whose,
        client: u64,
        number: u32,
    ) -> Result<SessionId, u32> {
        let mut state = self.state();
        let made = state.client_of(whose, client)?;
        if let Some((last, session)) = made.confirmed {
            if last == number && made.sessions.contains(&session) {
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
        Ok(id)
    }

    /// The client of a session, whose lease begins anew.
    pub(crate) fn session(&self, whose: &Whose, id: &SessionId) -> Option<u64> {
        let mut state = self.state();
        let client = state.sessions.get(id)?.client;
        state.client_of(whose, client).ok().map(|_| client)
    }

    /// Begin the call `number` in a slot of a session, whose client's lease begins anew.
    ///
    /// # Errors
    /// There is no such session or slot, or it is not the turn of `number`.
    pub(crate) fn begin(
        &self,
        whose: &Whose,
        session: SessionId,
        slot: u32,
        number: u32,
        keep: bool,
    ) -> Result<Begun<'_>, u32> {
        let mut guard = self.state();
        let state = &mut *guard;
        let there = state.sessions.get_mut(&session);
        let there = there.ok_or(nfs4_status::NFS4ERR_BADSESSION)?;
        let id = there.client;
        let client = state.clients.get_mut(&id).filter(|c| c.whose == *whose);
        let client = client.ok_or(nfs4_status::NFS4ERR_BADSESSION)?;
        let slot = usize::try_from(slot).unwrap_or(usize::MAX);
        let there = there.slots.get_mut(slot);
        let there = there.ok_or(nfs4_status::NFS4ERR_BADSLOT)?;
        let next = there.last.wrapping_add(1);
        if number != next && (number != there.last || there.last == 0) {
            return Err(nfs4_status::NFS4ERR_SEQ_MISORDERED);
        }
        if there.busy {
            // The one before is still being done, also if its connection is gone: nothing
            // is done after it that the client means to come after it.
            return Err(nfs4_status::NFS4ERR_DELAY);
        }
        client.seen = Instant::now();
        if number != next {
            let answer = there.answer.clone();
            return Ok(answer.map_or(Begun::Forgotten, Begun::Before));
        }
        client.calls += 1;
        let turn = Turn {
            of: self,
            session,
            slot,
            client: id,
        };
        let slot = Slot {
            last: number,
            busy: true,
            keep,
            answer: None,
        };
        let before = std::mem::replace(there, slot);
        state.holds_less(id, before.weight());
        Ok(Begun::New(turn))
    }

    fn keep(&self, turn: &Turn<'_>, answer: &[u8]) {
        let mut state = self.state();
        let kept = answer.len() <= MAX_KEPT && state.slot(turn).is_some_and(|slot| slot.keep);
        if kept && state.holds_more(turn.client, weight(answer.len())) {
            if let Some(slot) = state.slot(turn) {
                slot.answer = Some(answer.to_vec());
            }
        }
    }

    pub(crate) fn destroy_session(&self, whose: &Whose, id: &SessionId) -> bool {
        let mut state = self.state();
        let client = state.sessions.get(id).map(|s| s.client);
        let client = client.filter(|client| state.client_of(whose, *client).is_ok());
        if let Some(client) = client {
            state.end_session(client, id);
        }
        client.is_some()
    }

    /// The client is gone, with everything that it has.
    ///
    /// # Errors
    /// `whose` has no such client, or it has something still.
    pub(crate) fn destroy_client(&self, whose: &Whose, client: u64) -> Result<(), u32> {
        let mut state = self.state();
        let there = state.client_of(whose, client)?;
        if !(there.sessions.is_empty() && there.opens.is_empty()) {
            return Err(nfs4_status::NFS4ERR_CLIENTID_BUSY);
        }
        state.forget(client);
        Ok(())
    }

    /// `client` opens `file` for its owner `owner`.
    ///
    /// # Errors
    /// The client is gone since the call began, or has too many files open.
    pub(crate) fn open_file(
        &self,
        client: u64,
        owner: &[u8],
        file: FileHandle,
    ) -> Result<StateId, u32> {
        let mut state = self.state();
        // It asks again, and hears that it has no session.
        if !state.clients.contains_key(&client) {
            return Err(nfs4_status::NFS4ERR_DELAY);
        }
        let key = (client, owner.to_vec(), file);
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
            owner: key.1.clone(),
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
    /// `client` has no such open, or has opened the file again since.
    pub(crate) fn close_file(&self, client: u64, id: &StateId) -> Result<(), u32> {
        let mut state = self.state();
        state.open_now(client, id)?;
        state.forget_open(id.other());
        Ok(())
    }

    /// The client has the file open for less than before. What for is not kept, since each
    /// read and write is judged.
    ///
    /// # Errors
    /// As [`Self::close_file`].
    pub(crate) fn downgrade(&self, client: u64, id: &StateId) -> Result<StateId, u32> {
        let mut state = self.state();
        let open = state.open_now(client, id)?;
        open.changes = after(open.changes);
        Ok(StateId::of(id.other(), open.changes))
    }

    /// Whether the client has the state `id`, of a file or of locks.
    pub(crate) fn knows(&self, client: u64, id: &StateId) -> bool {
        let state = self.state();
        let id = id.other();
        let open = state.opens.get(&id).map(|open| open.client);
        let lock = || state.owners.get(&id).map(|owner| owner.client);
        open.or_else(lock) == Some(client)
    }

    /// Lock `range` of `file`, whose handle is `handle`.
    ///
    /// # Errors
    /// Somebody else has a part of it, or `client` has not what it says that it has.
    pub(crate) fn lock(
        &self,
        client: u64,
        (handle, file): (&FileHandle, CompositionId),
        locker: Locker,
        write: bool,
        range: Range,
    ) -> Result<StateId, NoLock> {
        let mut state = self.state();
        let unknown = || NoLock::Status(nfs4_status::NFS4ERR_BAD_STATEID);
        let by = match &locker {
            Locker::Lock(id) => Some(state.owner(client, file, id).ok_or_else(unknown)?),
            Locker::Open { open, owner } => {
                let there = state.opens.get(&open.other());
                let there = there.filter(|o| o.client == client && o.file == *handle);
                there.ok_or_else(unknown)?;
                state.owner_called(client, file, owner)
            }
        };
        let silent = state.in_the_way((client, by), file, write, range)?;
        let new = match &locker {
            Locker::Open { owner, .. } if by.is_none() => weight(owner.len()),
            _ => 0,
        };
        if !state.may_lock_one_more(client, file, new) {
            return Err(NoLock::Status(nfs4_status::NFS4ERR_SERVERFAULT));
        }
        for client in silent {
            state.forget(client);
        }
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
                }
                let there = state.files.entry(file).or_default();
                there.owners.insert((client, owner.clone()), by);
                let owner = LockOwner {
                    client,
                    name: owner,
                    file,
                    open,
                    changes: 0,
                };
                state.owners.insert(by, owner);
                by
            }
            (None, Locker::Lock(_)) => return Err(unknown()),
        };
        state.ranges(client, file, |locked| locked.lock(by, write, range));
        state.changed(by).ok_or_else(unknown)
    }

    /// Whether `client` could lock `range` for `owner`.
    ///
    /// # Errors
    /// Somebody else has a part of it.
    pub(crate) fn could_lock(
        &self,
        client: u64,
        file: CompositionId,
        owner: &[u8],
        write: bool,
        range: Range,
    ) -> Result<(), NoLock> {
        let state = self.state();
        let by = state.owner_called(client, file, owner);
        state.in_the_way((client, by), file, write, range).map(drop)
    }

    /// `range` is free, as far as the owner of `id` had it.
    ///
    /// # Errors
    /// There is no such lock, or it would be in more parts than somebody may have.
    pub(crate) fn unlock(
        &self,
        client: u64,
        file: CompositionId,
        id: &StateId,
        range: Range,
    ) -> Result<StateId, u32> {
        let mut state = self.state();
        let by = state.owner(client, file, id);
        let by = by.ok_or(nfs4_status::NFS4ERR_BAD_STATEID)?;
        let locked = state.locked_by(client, file);
        if locked.is_some_and(|locked| locked.splits(by, range))
            && !state.may_lock_one_more(client, file, 0)
        {
            return Err(nfs4_status::NFS4ERR_SERVERFAULT);
        }
        state.ranges(client, file, |locked| locked.unlock(by, range));
        state.changed(by).ok_or(nfs4_status::NFS4ERR_BAD_STATEID)
    }

    /// The client needs an owner of locks no more.
    ///
    /// # Errors
    /// It has none like that, or something is locked.
    pub(crate) fn free(&self, client: u64, id: &StateId) -> Result<(), u32> {
        let mut state = self.state();
        let by = id.other();
        let ours = state.opens.get(&by).is_some_and(|o| o.client == client);
        let file = state.owners.get(&by).filter(|o| o.client == client);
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
    fn client_of(&mut self, whose: &Whose, id: u64) -> Result<&mut Client, u32> {
        let client = self.clients.get_mut(&id).filter(|c| c.whose == *whose);
        // Not `CLID_INUSE`, by which a Linux mount is over: this lets it start anew.
        let client = client.ok_or(nfs4_status::NFS4ERR_STALE_CLIENTID)?;
        client.seen = Instant::now();
        Ok(client)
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
    fn room_for_one_more(&mut self, whose: &Whose, now: Instant) -> Result<(), u32> {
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

    /// The open `id` of `client`, if it is as that has it. When a program closes the file
    /// while another opens it, the client may not know yet that the second is served.
    fn open_now(&mut self, client: u64, id: &StateId) -> Result<&mut Open, u32> {
        let open = self.opens.get_mut(&id.other());
        let open = open.filter(|open| open.client == client);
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
            }
            if let Some(file) = self.files.get_mut(&owner.file) {
                file.owners.remove(&(client, owner.name));
            }
            files.entry(owner.file).or_default().insert(by);
        }
        self.holds_less(client, held);
        for (file, gone) in files {
            self.ranges(client, file, |locked| locked.forget(&gone));
        }
    }

    /// The owner that has the state `id`. How often it changed is not compared: a client
    /// that had no answer asks again with what it has, and asks for the same.
    fn owner(&self, client: u64, file: CompositionId, id: &StateId) -> Option<Other> {
        let by = id.other();
        let owner = self.owners.get(&by)?;
        (owner.client == client && owner.file == file).then_some(by)
    }

    fn owner_called(&self, client: u64, file: CompositionId, name: &[u8]) -> Option<Other> {
        let owners = &self.files.get(&file)?.owners;
        owners.get(&(client, name.to_vec())).copied()
    }

    /// Nothing is in the way of this lock but what these clients have, whose lease is over.
    /// The one that asks, by `(client, owner)`, has just said something.
    fn in_the_way(
        &self,
        (asks, by): (u64, Option<Other>),
        file: CompositionId,
        write: bool,
        range: Range,
    ) -> Result<HashSet<u64>, NoLock> {
        let now = Instant::now();
        let mut silent = HashSet::new();
        let all = self.files.get(&file).into_iter();
        let all = all.flat_map(|file| file.locked.values());
        for held in all.flat_map(|locked| locked.in_the_way(by, write, range)) {
            let holder = self.owners.get(&held.by).map(|owner| owner.client);
            let over = holder.filter(|holder| {
                let client = self.clients.get(holder);
                *holder != asks && client.is_some_and(|c| c.is_silent(now, LEASE))
            });
            silent.insert(over.ok_or(NoLock::Held(held.range, held.write))?);
        }
        Ok(silent)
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
    use kiseki_common::rights::Requester;

    use super::*;

    fn whose(tenant: u128) -> Whose {
        Requester::unidentified(OrgId(uuid::Uuid::from_u128(tenant))).whose()
    }

    fn with_session(of: &SessionManager, whose: &Whose, name: &[u8]) -> (u64, SessionId) {
        let (client, _) = of.client(whose, name, [1; 8]).unwrap();
        (client, of.create_session(whose, client, 1).unwrap())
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
        let begin = |slot, number| of.begin(&whose(1), session, slot, number, true);
        let Ok(Begun::New(turn)) = begin(0, 1) else {
            panic!("a new call");
        };
        assert_eq!(turn.client, client);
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
            of.create_session(&whose(1), client, number).unwrap();
        }
        assert!(of.session(&whose(1), &first).is_some());
        // One that had no answer asks again, and has no more of them for it.
        let again = || of.create_session(&whose(1), client, last).unwrap();
        assert_eq!(again(), again());
        assert!(of.session(&whose(1), &first).is_some());
        assert_eq!(
            of.client(&whose(1), b"a", [1; 8]),
            Ok((client, Some(last + 1)))
        );
        let last = of.create_session(&whose(1), client, last + 1).unwrap();
        assert!(of.session(&whose(1), &first).is_none());
        assert!(of.session(&whose(1), &last).is_some());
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
        assert!(of.session(&whose(1), &session).is_some());
        tokio::time::advance(FORGOTTEN + Duration::from_secs(1)).await;
        of.client(&whose(1), b"d", [1; 8]).unwrap();
        assert!(of.session(&whose(1), &session).is_none());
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
            assert_ne!(next, ours_before);
        }
        assert!(of.state().clients.len() <= MAX_CLIENTS + 1);
        let (next, _) = of.client(&ours, b"a", [3; 8]).unwrap();
        of.create_session(&ours, next, 1).unwrap();
        assert!(!of.state().clients.contains_key(&ours_before));
        assert_eq!(of.state().clients.len(), MAX_CLIENTS);
    }

    fn range(at: u64) -> Range {
        Range::of(at, 1).unwrap()
    }

    fn held(of: &SessionManager, tenant: u128) -> usize {
        let state = of.state();
        state.of.get(&whose(tenant)).map_or(0, |theirs| theirs.held)
    }

    /// `owner` locks something of file 0, which `open` is.
    fn lock(
        of: &SessionManager,
        client: u64,
        (open, owner): (StateId, &[u8]),
        write: bool,
        range: Range,
    ) -> Result<StateId, NoLock> {
        let (handle, id) = file(0);
        let owner = owner.to_vec();
        of.lock(
            client,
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
            opens.push(of.open_file(a, b"o", file(number).0).unwrap());
        }
        // An owner and its range.
        let x = lock(&of, a, (opens[0], b"x"), false, range(0)).unwrap();
        assert_eq!(held(&of, 1), MAX_HELD);
        for owner in [b"x", b"y"] {
            let more = lock(&of, a, (opens[0], owner), false, range(5));
            assert_eq!(more, Err(NoLock::Status(FULL)));
        }
        let (handle, id) = file(0);
        assert_eq!(of.open_file(b, b"o", handle), Err(FULL));
        // What is there can be opened again, and somebody else has nothing of this.
        of.open_file(a, b"o", file(1).0).unwrap();
        of.open_file(other, b"o", handle).unwrap();
        assert_eq!(held(&of, 2), 1);
        // An answer is not kept then.
        let begin = |number| of.begin(&whose(1), session, 0, number, true);
        for (number, kept) in [(1, false), (2, true), (3, true)] {
            let Ok(Begun::New(turn)) = begin(number) else {
                panic!("a new call");
            };
            turn.answered(b"done");
            assert_eq!(matches!(begin(number), Ok(Begun::Before(_))), kept);
            if number == 1 {
                of.unlock(a, id, &x, range(0)).unwrap();
                assert_eq!(held(&of, 1), MAX_HELD - 1);
            }
        }
        assert_eq!(held(&of, 1), MAX_HELD);
        assert!(of.destroy_session(&whose(1), &session));
        of.free(a, &x).unwrap();
        assert_eq!(held(&of, 1), MAX_HELD - 2);
        lock(&of, a, (opens[0], b"x"), false, range(0)).unwrap();
        of.close_file(a, &opens[0]).unwrap();
        assert_eq!(held(&of, 1), MAX_HELD - 3);
        // A long name weighs more.
        of.open_file(b, &[b'n'; 256], handle).unwrap();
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
        let ours = of.open_file(a, b"o", handle).unwrap();
        let theirs = of.open_file(b, b"o", handle).unwrap();
        let all = Range::of(0, u64::MAX).unwrap();
        let x = lock(&of, a, (ours, b"x"), false, all).unwrap();
        for part in 1..u64::try_from(MAX_RANGES).unwrap() {
            of.unlock(a, id, &x, range(2 * part)).unwrap();
        }
        assert_eq!(held(&of, 1), 2 + MAX_RANGES);
        assert_eq!(of.unlock(a, id, &x, range(100)), Err(FULL));
        let more = lock(&of, a, (ours, b"y"), false, range(0));
        assert_eq!(more, Err(NoLock::Status(FULL)));
        lock(&of, b, (theirs, b"x"), false, range(0)).unwrap();
        // What makes no more of them is done.
        of.unlock(a, id, &x, range(0)).unwrap();
        of.unlock(a, id, &x, all).unwrap();
        assert_eq!(held(&of, 1), 2);
        lock(&of, b, (theirs, b"x"), true, all).unwrap();
    }

    /// Who is silent keeps its locks while its own call is done, and for a lease after that.
    #[tokio::test(start_paused = true)]
    async fn a_lease_lasts_as_long_as_a_call() {
        let of = SessionManager::new();
        let (a, session) = with_session(&of, &whose(1), b"a");
        let (b, _) = with_session(&of, &whose(1), b"b");
        let handle = file(0).0;
        let [ours, theirs] = [a, b].map(|c| of.open_file(c, b"o", handle).unwrap());
        lock(&of, a, (ours, b"x"), true, range(0)).unwrap();
        let wants = || lock(&of, b, (theirs, b"x"), true, range(0));
        let Ok(Begun::New(turn)) = of.begin(&whose(1), session, 0, 1, true) else {
            panic!("a new call");
        };
        tokio::time::advance(LEASE * 3).await;
        assert_eq!(wants(), Err(NoLock::Held(range(0), true)));
        drop(turn);
        tokio::time::advance(LEASE).await;
        assert_eq!(wants(), Err(NoLock::Held(range(0), true)));
        // A call that is refused does not count.
        assert!(of.begin(&whose(1), session, 0, 7, true).is_err());
        assert!(of.begin(&whose(1), session, 99, 1, true).is_err());
        tokio::time::advance(Duration::from_millis(1)).await;
        wants().unwrap();
        assert_eq!(held(&of, 1), 3);
    }

    /// Who asks for a session again has the same one, unless it was ended since.
    #[test]
    fn a_session_is_made_once() {
        let of = SessionManager::new();
        let (client, first) = with_session(&of, &whose(1), b"a");
        let again = || of.create_session(&whose(1), client, 1).unwrap();
        assert_eq!(again(), first);
        assert!(of.destroy_session(&whose(1), &first));
        let next = again();
        assert_ne!(next, first);
        assert!(of.session(&whose(1), &next).is_some());
    }

    /// A client that comes back with a new session is there again.
    #[tokio::test(start_paused = true)]
    async fn a_new_session_begins_a_lease() {
        let of = SessionManager::new();
        let [a, b] = [b"a", b"b"].map(|name| with_session(&of, &whose(1), name).0);
        let opens = [a, b].map(|c| of.open_file(c, b"o", file(0).0).unwrap());
        lock(&of, a, (opens[0], b"x"), true, range(0)).unwrap();
        tokio::time::advance(LEASE).await;
        of.create_session(&whose(1), a, 2).unwrap();
        tokio::time::advance(LEASE).await;
        let wants = || lock(&of, b, (opens[1], b"x"), true, range(0));
        assert_eq!(wants(), Err(NoLock::Held(range(0), true)));
        tokio::time::advance(Duration::from_millis(1)).await;
        wants().unwrap();
    }

    /// Nobody loses a lock to a request that is refused for another one's.
    #[tokio::test(start_paused = true)]
    async fn who_is_silent_loses_nothing_for_nothing() {
        let of = SessionManager::new();
        let clients = [b"a", b"b", b"c"].map(|name| with_session(&of, &whose(1), name).0);
        let opens = clients.map(|c| of.open_file(c, b"o", file(0).0).unwrap());
        let [a, b, c] = clients;
        lock(&of, a, (opens[0], b"x"), true, range(0)).unwrap();
        tokio::time::advance(LEASE + Duration::from_secs(1)).await;
        lock(&of, b, (opens[1], b"x"), true, range(1)).unwrap();
        assert!(of.client(&whose(1), b"b", [1; 8]).is_ok());
        let both = Range::of(0, 2).unwrap();
        let got = lock(&of, c, (opens[2], b"x"), true, both);
        assert_eq!(got, Err(NoLock::Held(range(1), true)));
        of.could_lock(c, file(0).1, b"x", true, range(0)).unwrap();
        assert!(of.knows(a, &opens[0]));
        lock(&of, c, (opens[2], b"x"), true, range(0)).unwrap();
        assert!(!of.knows(a, &opens[0]));
    }
}
