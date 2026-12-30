//! A part of a chunk that is kept durably, and the older ones that go for it
//! (ADR-003 Rev 3, "Retiring an epoch").
//!
//! What a client writes may be lost with all nodes that have it only in memory
//! (I-L5). What is sealed again takes the place of something that was on the
//! disks already. So it has to be there too before that goes.

use std::sync::Arc;

use kiseki_block::{BlockError, DeviceBackend as _, DevicePool, Extent, PlaceState};
use kiseki_common::ids::ChunkId;
use kiseki_common::locks::LockOrDie as _;
use kiseki_crypto::chunk_id::digest_of;
use kiseki_crypto::envelope::Envelope;
use parking_lot::RwLock;

use super::{free_all, part_of, ChunkEntry, ChunkFlusher, PersistentChunkStore};
use crate::error::ChunkError;
use crate::persistent::encoding::{ChunkRecord, FragmentRecord};
use crate::store::{has_room, ChunkOps as _, FragmentSet, WHOLE_COPY};

type Store = RwLock<PersistentChunkStore>;

/// See [`ChunkOps::keep_durably`](crate::ChunkOps::keep_durably).
pub(super) fn fragment(
    store: &Store,
    index: u32,
    part: Envelope,
    pool: &str,
    digest: [u8; 32],
    kept: &dyn Fn(),
) -> Result<(), ChunkError> {
    let (chunk_id, set) = (part.chunk_id, part.auth_tag);
    let is_here = {
        let store = store.read();
        let mut here = store.fragments_of(&chunk_id, index).into_iter();
        let ours = here.find(|f| f.auth_tag == set);
        if ours.as_ref().is_some_and(|f| f.durable) {
            kept();
            return Ok(());
        }
        ours.is_some()
    };
    // Also if it has that fragment: what became of its bytes is not known. It gives their space
    // back, so that needs no room, and a full node can let the older one go.
    let bytes = &part.ciphertext;
    let written = Written::durably(store, bytes, digest, !is_here, |store, bytes| {
        let extent = store.alloc(bytes.len() as u64, store.tier_of(pool))?;
        let written = store.device.write(&extent, bytes);
        Ok((vec![extent], written.err()))
    })?;
    let at = written.extents[0];
    let record = FragmentRecord {
        chunk_id: chunk_id.0,
        fragment_index: index,
        extent_offset: at.offset,
        extent_length: at.length,
        data_bytes: part.ciphertext.len() as u64,
        nonce: part.nonce,
        auth_tag: set,
        system_epoch: part.system_epoch.0,
        tenant_epoch: part.tenant_epoch.map(|e| e.0),
        tenant_wrapped_material: part.tenant_wrapped_material,
        pool_name: pool.to_owned(),
        durable: false,
    };
    {
        let store = store.read();
        written.may_be_recorded()?;
        store.record_fragment(record)?;
    }
    // The record too.
    written.flusher.flush()?;
    let store = store.read();
    let fragments = store.fragments.lock();
    let mut fragments = fragments.lock_or_die("persistent_store.fragments");
    let sets = fragments.get_mut(&(chunk_id, index));
    let ours = |f: &&mut FragmentRecord| f.auth_tag == set && at == f.extent();
    let ours = sets.and_then(|sets| sets.iter_mut().find(ours));
    let ours = ours.ok_or_else(|| {
        ChunkError::Io("the fragment was written again, moved or freed meanwhile".into())
    })?;
    ours.durable = true;
    kept();
    Ok(())
}

/// The whole copy of this node becomes `copy`, if that is of a later epoch.
pub(super) fn whole(
    store: &Store,
    copy: Envelope,
    digest: [u8; 32],
    kept: &dyn Fn(),
) -> Result<(), ChunkError> {
    let id = copy.chunk_id;
    let epoch = copy.system_epoch.0;
    // Whether it is older than this one.
    let is_older = |store: &PersistentChunkStore| {
        let here = store.fragment_sets(&id, WHOLE_COPY);
        let here = here.first().ok_or(ChunkError::NotFound(id))?;
        Ok::<_, ChunkError>(here.epoch < epoch)
    };
    // What is here now is synced too, and is still what was asked for. If it is this call's, nothing
    // was lost on the way. Of another's it cannot be known whether a sync has failed before.
    let is_there = |flusher: &ChunkFlusher| {
        flusher.flush()?;
        let store = store.read();
        if is_older(&store)? {
            return Err(ChunkError::Io("an older copy came meanwhile".into()));
        }
        kept();
        Ok(())
    };
    let tier = {
        let store = store.read();
        if !is_older(&store)? {
            // Whoever put it here may not have waited for the disk.
            let flusher = store.flusher();
            drop(store);
            return is_there(&flusher);
        }
        let chunks = store.chunks.lock().lock_or_die("persistent_store.chunks");
        let pool = chunks.get(&id).map(|e| e.record.pool_name.clone());
        drop(chunks);
        pool.and_then(|pool| store.tier_of(&pool))
    };
    let written = Written::durably(store, &copy.ciphertext, digest, true, |store, bytes| {
        if bytes.is_empty() {
            return Ok((Vec::new(), None));
        }
        Ok((store.alloc_and_write_chunked(bytes, tier)?, None))
    })?;
    {
        let store = store.read();
        let changing = store.one_at_a_time(&id);
        // Somebody else may have been here, or it was freed.
        let still = is_older(&store);
        if matches!(still, Ok(true)) {
            written.may_be_recorded()?;
            let gone = store.swap_whole(copy, &written.extents)?;
            drop(changing);
            store.release(&gone);
        } else {
            written.given_up();
            still?;
        }
    }
    is_there(&written.flusher)
}

/// Bytes that are on the disk and that no record names yet.
struct Written {
    extents: Vec<Extent>,
    pool: Arc<DevicePool>,
    flusher: ChunkFlusher,
}

impl Written {
    /// Writes `bytes` to new space, waits without the lock until they are on the disk, and reads
    /// them back.
    fn durably(
        store: &Store,
        bytes: &[u8],
        digest: [u8; 32],
        needs_room: bool,
        write: impl FnOnce(
            &PersistentChunkStore,
            &[u8],
        ) -> Result<(Vec<Extent>, Option<BlockError>), ChunkError>,
    ) -> Result<Self, ChunkError> {
        let (pool, flusher) = {
            let store = store.read();
            (Arc::clone(&store.pool), store.flusher())
        };
        let (used, total) = pool.capacity();
        if needs_room && !has_room(used, total) {
            let why = "less than a twentieth of this node's devices is free";
            return Err(ChunkError::Io(why.into()));
        }
        // A sync of somebody else may be told about a failed write of ours.
        let failed = pool.failed_syncs();
        let (extents, error) = write(&store.read(), bytes)?;
        let written = Self {
            extents,
            pool,
            flusher,
        };
        let on_disk = error.map_or(Ok(()), |e| Err(ChunkError::Io(e.to_string())));
        let on_disk = on_disk.and_then(|()| written.flusher.flush());
        let on_disk = on_disk.and_then(|()| written.reads_as(bytes.len(), digest, failed));
        match on_disk {
            Ok(()) => Ok(written),
            Err(e) => {
                written.given_up();
                Err(e)
            }
        }
    }

    fn reads_as(&self, length: usize, digest: [u8; 32], failed: u64) -> Result<(), ChunkError> {
        if self.pool.failed_syncs() != failed {
            return Err(ChunkError::Io("a device failed during the sync".into()));
        }
        let mut there = Vec::with_capacity(length);
        for extent in &self.extents {
            let read = self.pool.read(extent);
            there.extend(read.map_err(|e| ChunkError::Io(e.to_string()))?);
        }
        there.truncate(length);
        if digest_of(&there) != digest {
            return Err(ChunkError::Io("not the bytes that were sent".into()));
        }
        Ok(())
    }

    /// For a caller that has the store's lock until the record is there: whoever empties a device
    /// waits for that before the records are looked at. If not, the space is given back.
    fn may_be_recorded(&self) -> Result<(), ChunkError> {
        let apart = |e: &Extent| {
            let device = self.pool.shown(&self.pool.device_of(e));
            device.is_none_or(|d| d.place.state != PlaceState::Healthy)
        };
        if self.extents.iter().any(apart) {
            self.given_up();
            return Err(ChunkError::Io("the device is emptied now".into()));
        }
        Ok(())
    }

    /// No record ever named them.
    fn given_up(&self) {
        free_all(&*self.pool, &self.extents);
    }
}

impl PersistentChunkStore {
    /// With the references and holds that it has now. Returns the space of the old bytes. For
    /// a caller that has [`Self::one_at_a_time`].
    fn swap_whole(&self, copy: Envelope, to: &[Extent]) -> Result<Vec<Extent>, ChunkError> {
        let id = copy.chunk_id;
        let record = {
            let chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
            chunks.get(&id).map(|e| e.record.clone())
        };
        let mut record = record.ok_or(ChunkError::NotFound(id))?;
        record.set_extents(to);
        let record = ChunkRecord {
            data_bytes: copy.ciphertext.len() as u64,
            nonce: copy.nonce,
            auth_tag: copy.auth_tag,
            system_epoch: copy.system_epoch.0,
            tenant_epoch: copy.tenant_epoch.map(|e| e.0),
            tenant_wrapped_material: copy.tenant_wrapped_material,
            ..record
        };
        // If this fails, what the record says now is not known, so all the space stays.
        self.meta.put_chunk(&record)?;
        let mut chunks = self.chunks.lock().lock_or_die("persistent_store.chunks");
        let entry = ChunkEntry {
            record,
            extents: to.to_vec(),
        };
        Ok(chunks.insert(id, entry).map_or(Vec::new(), |e| e.extents))
    }

    /// See [`ChunkOps::drop_older`](crate::ChunkOps::drop_older).
    pub(super) fn drop_sets_up_to(
        &self,
        chunk_id: &ChunkId,
        index: u32,
        kept: FragmentSet,
        up_to: u64,
    ) -> Result<bool, ChunkError> {
        let changing = self.one_at_a_time(chunk_id);
        let here = self.fragments_of(chunk_id, index);
        let is_kept = |f: &&FragmentRecord| f.auth_tag == kept && f.durable;
        if !here.iter().any(|f| is_kept(&f) && f.system_epoch > up_to) {
            return Ok(false);
        }
        let old = |f: &&FragmentRecord| f.system_epoch <= up_to;
        // Also those of a device that is away: they must not come back with it.
        let mut gone: Vec<_> = {
            let away = self.away.lock().lock_or_die("persistent_store.away");
            let there = away.get(chunk_id).into_iter().flat_map(|a| &a.fragments);
            let there = there.filter(|f| f.fragment_index == index).filter(old);
            there.map(part_of).collect()
        };
        let old: Vec<&FragmentRecord> = here.iter().filter(old).collect();
        if gone.is_empty() && old.is_empty() {
            return Ok(true);
        }
        let away = gone.clone();
        gone.extend(old.iter().map(|f| part_of(f)));
        self.meta.remove_fragments(chunk_id, &gone)?;
        {
            let mut fragments = self
                .fragments
                .lock()
                .lock_or_die("persistent_store.fragments");
            if let Some(sets) = fragments.get_mut(&(*chunk_id, index)) {
                sets.retain(|f| f.system_epoch > up_to);
            }
        }
        drop(changing);
        self.forget_away(chunk_id, &away);
        self.release(&old.iter().map(|f| f.extent()).collect::<Vec<_>>());
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
