//! The part of this node's disks that records of operations may take (`I-A8`, ADR-009 §4): it is
//! measured, told to the group's leader, and who gets no place is told to the recorder.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiseki_audit::operations::group::{Ask, Asked, Link as _};
use kiseki_audit::operations::ledger::{Change, Room};
use kiseki_audit::operations::places::{Filled, Full, Places, SpoolRoom, LASTS};
use kiseki_audit::operations::recorder::{By, Recorder};
use kiseki_chunk::{AsyncChunkOps, OnDevice};
use kiseki_common::ids::NodeId;
use kiseki_common::locks::LockOrDie as _;
use tokio::time::Instant;

use super::running::SPOOL;
use super::ToTheLeader;
use crate::system_disk::fs_stats;

/// As often as a file is closed.
const TELL_EVERY: Duration = Duration::from_secs(10);
/// It is measured each third time.
const MEASURE_EVERY: u32 = 3;
/// In thousandths of a device: half of what segments may take. The alert comes here.
const HALF: u64 = 50;

/// Where records of operations are on this node.
#[derive(Clone)]
pub struct Disks {
    chunks: Arc<dyn AsyncChunkOps>,
    data_dir: PathBuf,
    /// The room for segments if there is no data device that is measured.
    otherwise: u64,
    stored_percent: u64,
    /// Whether segments are in files on the filesystem of the spool.
    shared: bool,
    /// What segments took when it was measured last, on all devices.
    segments: Arc<AtomicU64>,
    /// The size of the disk of `data_dir`, and what is free, when it last said so.
    disk: Arc<Mutex<(u64, u64)>>,
}

impl Disks {
    /// `stored_percent`: so many bytes are on all disks for each 100 of a segment. `shared`:
    /// whether the data is in files on the filesystem of `data_dir`.
    #[must_use]
    pub fn new(
        chunks: Arc<dyn AsyncChunkOps>,
        data_dir: &Path,
        otherwise: u64,
        stored_percent: u64,
        shared: bool,
    ) -> Self {
        Self {
            chunks,
            data_dir: data_dir.to_owned(),
            otherwise,
            stored_percent,
            shared,
            segments: Arc::default(),
            disk: Arc::default(),
        }
    }

    async fn measure(&self) -> Filled {
        let devices = self.chunks.segments_on_devices().await;
        let all = devices.iter().map(|d| d.taken).sum();
        self.segments.store(all, Ordering::Relaxed);
        filled(&devices, self.otherwise, self.stored_percent)
    }

    /// What the spool may take now. May block.
    #[must_use]
    pub fn of_spool(&self) -> SpoolRoom {
        let segments = self.segments.load(Ordering::Relaxed);
        let segments = if self.shared { segments } else { 0 };
        let group = of_the_group(&self.data_dir.join("raft"));
        let mut last = self.disk.lock().lock_or_die("audit.disk");
        let now = fs_stats(&self.data_dir);
        if now.0 > 0 {
            *last = now;
        }
        spool_room(*last, group, segments)
    }
}

/// The device that is fullest of segments, and the size of those that they go to first.
fn filled(devices: &[OnDevice], otherwise: u64, stored_percent: u64) -> Filled {
    let here = devices.iter().filter(|d| d.goes_here).map(|d| d.total);
    let capacity = if devices.is_empty() {
        otherwise
    } else {
        here.sum()
    };
    let room = Room {
        capacity,
        stored_percent,
    };
    let of = devices.iter().map(|d| Filled {
        device: d.device_id,
        taken: d.taken,
        total: d.total,
        room,
    });
    let nothing = Filled {
        device: [0; 16],
        taken: 0,
        total: 0,
        room,
    };
    of.max_by_key(Filled::part).unwrap_or(nothing)
}

/// A tenth of the disk, less what the audit group has there, but half of it at most, and less the
/// segments that are on it. If the disk has never said anything there is no limit by its size.
fn spool_room((total, free): (u64, u64), group: u64, segments: u64) -> SpoolRoom {
    if total == 0 {
        return SpoolRoom {
            may_take: u64::MAX,
            disk_free: u64::MAX,
        };
    }
    let tenth = total / 10;
    let left = tenth - group.min(tenth / 2);
    SpoolRoom {
        may_take: left.saturating_sub(segments),
        disk_free: free,
    }
}

/// The audit group's log and snapshots.
fn of_the_group(raft: &Path) -> u64 {
    let entries = std::fs::read_dir(raft).into_iter().flatten().flatten();
    let own = entries.filter(|e| e.file_name().to_string_lossy().starts_with("audit"));
    own.map(|entry| size(&entry.path())).sum()
}

/// Of a file, or of all that is in a directory. What is gone meanwhile has none.
fn size(path: &Path) -> u64 {
    match std::fs::symlink_metadata(path) {
        Ok(there) if there.is_dir() => {
            let entries = std::fs::read_dir(path).into_iter().flatten().flatten();
            entries.map(|entry| size(&entry.path())).sum()
        }
        Ok(there) => there.len(),
        Err(_) => 0,
    }
}

/// What an admin sees of it.
#[derive(Clone)]
pub struct Gauges {
    /// Since when something waits for a tenant's receiver.
    pub waits: prometheus::IntGauge,
    /// Of the audit group's own events.
    pub ages: super::ages::Gauges,
    /// Thousandths of the fullest device.
    pub filled: prometheus::IntGauge,
    /// 1 if nobody gets a place, by what the group or the spool says.
    pub stopped: prometheus::IntGauge,
    /// So many tenants get none, if it is not all.
    pub without: prometheus::IntGauge,
    /// Bytes in the spool, and how many may be there.
    pub spool: [prometheus::IntGauge; 2],
}

/// What this node says and hears, for as long as it runs.
pub(super) struct Telling {
    pub way: ToTheLeader,
    pub disks: Disks,
    pub recorder: Arc<Recorder>,
    pub gauges: Option<Gauges>,
}

/// What was said and heard until now.
struct Said {
    begun: Instant,
    heard: Instant,
}

impl Said {
    /// The room to tell now, if the group goes by another one. Nobody may count on more than the
    /// smallest node has. If that is not known, a node does not say that there is more than the
    /// group believes: a higher limit counts for old records too, and cannot be taken back.
    fn next(&self, own: Room, places: &Places, now: Instant) -> Option<Room> {
        let next = match (places.smallest, places.known) {
            (Some(room), _) => room,
            (None, Some(known)) if own.fits().is_some_and(|own| own < known) => own,
            (None, None) if now - self.begun >= LASTS => own,
            _ => return None,
        };
        (places.known != next.fits()).then_some(next)
    }

    /// Who gets no place, or `None` if that stays as it was: for a while.
    fn full(&mut self, places: Option<&Places>, now: Instant) -> Option<Full> {
        if let Some(full) = places.and_then(|p| p.full.clone()) {
            self.heard = now;
            return Some(full);
        }
        // The records wait in the spool, and that is as far as this node goes by itself.
        (now - self.heard >= LASTS).then(Full::default)
    }
}

impl Telling {
    pub async fn run(self) {
        let now = Instant::now();
        let mut said = Said {
            begun: now,
            heard: now,
        };
        let mut warned = false;
        let mut filled = self.disks.measure().await;
        let mut round = 0_u32;
        loop {
            self.round(&mut said, filled).await;
            let much = filled.part() >= HALF;
            if much && !warned {
                tracing::warn!(
                    device = %uuid::Uuid::from_bytes(filled.device),
                    taken = filled.taken,
                    total = filled.total,
                    "audit records take half of what they may on this device: from 9 % on no \
                     operation of any tenant of the cluster leaves one. A larger device helps at \
                     once, a lower limit only later"
                );
            }
            warned = much;
            tokio::time::sleep(TELL_EVERY).await;
            round = (round + 1) % MEASURE_EVERY;
            if round == 0 {
                filled = self.disks.measure().await;
            }
        }
    }

    async fn round(&self, said: &mut Said, filled: Filled) {
        let node = NodeId(self.way.node);
        let places = Asked(self.way.clone()).filled(node, filled).await;
        let places = places.inspect_err(|error| {
            tracing::debug!(%error, "the audit group does not say who has room for records");
        });
        let places = places.ok();
        let now = Instant::now();
        if let Some(full) = said.full(places.as_ref(), now) {
            self.recorder.set_full(By::Group, full);
        }
        let next = places.and_then(|places| said.next(filled.room, &places, now));
        if let Some(room) = next {
            let change = Change::Room {
                node,
                // The leader says when.
                at_ms: 0,
                room,
            };
            // The next answer says whether it got there.
            let _ = self.way.ask(Ask::Change(change)).await;
        }
        if let Some(gauges) = &self.gauges {
            let without = self.recorder.without_room();
            gauges.stopped.set(i64::from(without.is_none()));
            let without = without.map_or(0, |tenants| tenants as u64);
            let disks = self.disks.clone();
            let spool = tokio::task::spawn_blocking(move || {
                let there = size(&disks.data_dir.join(SPOOL));
                [there, disks.of_spool().may_take]
            });
            let [there, may] = spool.await.unwrap_or_default();
            let set = |gauge: &prometheus::IntGauge, to: u64| {
                gauge.set(i64::try_from(to).unwrap_or(i64::MAX));
            };
            set(&gauges.filled, filled.part());
            set(&gauges.without, without);
            set(&gauges.spool[0], there);
            set(&gauges.spool[1], may);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_audit::operations::ledger::Ledger;
    use kiseki_common::cluster_nodes::ClusterNodes;

    const fn room(capacity: u64) -> Room {
        Room {
            capacity,
            stored_percent: 300,
        }
    }

    /// Segments that went to the small device, because the others were full, stop the records too.
    #[test]
    fn the_device_with_the_largest_part_counts() {
        let of = |n: u8, taken, total, goes_here| OnDevice {
            device_id: [n; 16],
            taken,
            total,
            goes_here,
        };
        let devices = [
            of(1, 50, 1000, true),
            of(2, 9, 100, false),
            of(3, 60, 1000, true),
        ];
        let told = filled(&devices, 7, 300);
        assert_eq!((told.device, told.part()), ([2; 16], 90));
        assert_eq!(told.room, room(2000));
        // The data is in memory or in a file that nobody measures.
        let told = filled(&[], 7, 300);
        assert_eq!((told.part(), told.room), (0, room(7)));
    }

    #[test]
    fn the_spool_has_what_the_group_and_the_segments_leave() {
        let of = |group, segments| spool_room((1000, 70), group, segments).may_take;
        assert_eq!(of(0, 0), 100);
        assert_eq!(of(30, 0), 70);
        // The group's own files are bounded by nothing yet: records still have half.
        assert_eq!(of(900, 0), 50);
        assert_eq!(of(30, 50), 20);
        assert_eq!(of(30, 90), 0);
        assert_eq!(spool_room((1000, 70), 0, 0).disk_free, 70);
        // The disk did not say.
        assert_eq!(spool_room((0, 0), 5, 5).may_take, u64::MAX);
    }

    #[test]
    fn only_the_files_of_the_audit_group_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [("audit/a/b", 5), ("audit.snapshot", 7), ("keys/c", 100)] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![0; bytes]).unwrap();
        }
        assert_eq!(of_the_group(dir.path()), 12);
        assert_eq!(of_the_group(&dir.path().join("none")), 0);
    }

    /// `I-A8`, from the bytes on the device to the request. A copy that no list has counts too.
    #[tokio::test]
    async fn a_device_that_is_full_of_segments_stops_the_records() {
        let dir = tempfile::tempdir().unwrap();
        let (device, meta) = (dir.path().join("device"), dir.path().join("meta"));
        let store = kiseki_chunk::PersistentChunkStore::init(&device, &meta, 100 << 20);
        let chunks = kiseki_chunk::arc_async(store.unwrap());
        let envelope = |n: u8, bytes: usize| kiseki_crypto::envelope::Envelope {
            ciphertext: vec![n; bytes],
            auth_tag: [n; 16],
            nonce: [n; 12],
            system_epoch: kiseki_common::tenancy::KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
            chunk_id: kiseki_common::ids::ChunkId([n; 32]),
        };
        let alone = std::collections::BTreeMap::new();
        let group = kiseki_audit::raft::OpenRaftAuditStore::new(1, &alone, None);
        let others = crate::audit_forward::GrpcForwardTransport::plaintext(
            ClusterNodes::default(),
            "n".into(),
        );
        let telling = Telling {
            way: ToTheLeader {
                group: Arc::new(group.await.unwrap()),
                node: 1,
                others: Arc::new(others.unwrap()),
            },
            disks: Disks::new(Arc::clone(&chunks), dir.path(), 5, 300, true),
            recorder: Recorder::new(10, 1, 0, super::super::running::now_ms),
            gauges: None,
        };
        let mut said = Said {
            begun: Instant::now(),
            heard: Instant::now(),
        };
        // Tenants' data is no matter.
        let data = envelope(1, 20 << 20);
        chunks.write_chunk(data, "default").await.unwrap();
        let segments = kiseki_chunk::AUDIT_SEGMENTS;
        for (n, mib, without) in [(2, 7, Some(0)), (3, 4, None)] {
            let segment = envelope(n, mib << 20);
            chunks.write_chunk(segment, segments).await.unwrap();
            let filled = telling.disks.measure().await;
            assert_eq!(filled.room.capacity, filled.total);
            telling.round(&mut said, filled).await;
            assert_eq!(telling.recorder.without_room(), without, "{filled:?}");
        }
        // The group knows what this node has. It was told in the second round, when it had said
        // what it knew in the first.
        let listed = telling.way.group.operations(Ledger::listed).await;
        let known = listed.unwrap().nodes[&1];
        let filled = telling.disks.measure().await;
        assert_eq!(known, filled.room.fits());
        let segments = telling.disks.segments.load(Ordering::Relaxed);
        assert!(segments >= 11 << 20, "the spool has less for them");
    }

    #[tokio::test]
    async fn the_group_is_told_the_smallest_room() {
        let now = Instant::now();
        let said = Said {
            begun: now,
            heard: now,
        };
        let own = room(900);
        let next = |smallest, known, at| {
            let places = Places {
                full: None,
                smallest,
                known,
            };
            said.next(own, &places, at)
        };
        let later = now + LASTS;
        assert_eq!(next(None, None, now), None);
        assert_eq!(next(None, None, later), Some(own));
        let small = room(600);
        assert_eq!(next(Some(small), None, now), Some(small));
        assert_eq!(next(Some(small), Some(300), now), Some(small));
        assert_eq!(next(Some(small), Some(200), now), None);
        // After a restart, while another node is away: what the group knows stays.
        assert_eq!(next(None, Some(200), later), None);
        assert_eq!(next(None, Some(300), later), None);
        // It has lost a disk.
        assert_eq!(next(None, Some(301), now), Some(own));
        assert_eq!(next(Some(own), Some(200), now), Some(own));
        // It does not know its own size, and neither does the group.
        let places = Places {
            full: None,
            smallest: None,
            known: None,
        };
        assert_eq!(said.next(room(0), &places, later), None);
    }

    /// What the group said counts for a minute, and then this node goes by its spool.
    #[tokio::test]
    async fn an_old_answer_does_not_stop_a_node() {
        let now = Instant::now();
        let mut said = Said {
            begun: now,
            heard: now,
        };
        let places = |full| Places {
            full,
            smallest: None,
            known: None,
        };
        let all = places(Some(Full::All));
        assert_eq!(said.full(Some(&all), now), Some(Full::All));
        let almost = now + LASTS - Duration::from_secs(1);
        assert_eq!(said.full(None, almost), None);
        assert_eq!(said.full(Some(&places(None)), almost), None);
        assert_eq!(said.full(None, now + LASTS), Some(Full::default()));
    }

    /// A disk that does not answer once is as large as it was.
    #[test]
    fn a_silent_disk_keeps_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let chunks = kiseki_chunk::arc_async(kiseki_chunk::store::ChunkStore::new());
        let disks = Disks::new(chunks, dir.path(), 5, 300, true);
        let may_take = disks.of_spool().may_take;
        assert!((1..u64::MAX).contains(&may_take));
        dir.close().unwrap();
        assert_eq!(disks.of_spool().may_take, may_take);
    }
}
