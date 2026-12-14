# `/mnt/fast-meta` and `/mnt/fast-small` get byte-identical filesystems

**Raised** 2026-12-14 · **Role** implementer → architect ·
**Status** OPEN · **Severity** medium (performance, not correctness)

ADR-049 separates metadata from bulk onto distinct mounts so that
"payload bandwidth and metadata fsync latency" stop contending. The
mounts are separated. **Their filesystems are not tuned apart at all.**

## 1. The finding

`infra/gcp/scripts/setup-raw-storage.sh:99-100` calls **one function
twice**:

```sh
provision_lvm_mount kiseki_small data "${SMALL_MOUNT}" fast-small "${SMALL_DEVS[@]}"
provision_lvm_mount kiseki_meta  data "${META_MOUNT}"  fast-meta  "${META_DEVS[@]}"
```

`provision_lvm_mount` (`:62-97`) applies, identically to both:

| step | value | both mounts |
|---|---|---|
| `lvcreate` | `-i <stripes> -I 64k` | same |
| `mkfs.ext4` | `-F -L <label> -E lazy_itable_init=0,lazy_journal_init=0` | same |
| `mount` | `-o noatime,discard` | same |
| `/etc/fstab` | `ext4 noatime,discard 0 0` | same |

**Only the label differs.** Not set for either: `commit=`, `data=`
(so both inherit `data=ordered`), journal size (`-J size=`), external
journal (`-J device=`), `stripe=`/`stride=` geometry hints, or
`nobarrier`.

## 2. Why that is wrong in opposite directions

The two mounts have close to inverse access patterns:

| | `/mnt/fast-meta` | `/mnt/fast-small` |
|---|---|---|
| holds | Raft log, intent, composition, chunk meta | SmallObjectStore |
| fsync points | **F1 · F2 · F3** | — |
| write shape | many small synchronous barriers | fjall LSM, larger, batchier |
| wants | fsync latency | write bandwidth |

One mount is the system's entire synchronous-durability path; the other
is a payload store. Tuning them identically means at least one is wrong,
and the ADR's stated purpose for separating them is only half-achieved —
separate **mounts** (so separate jbd2 journals, which is real and does
matter) but not separate **tuning**.

## 3. Specific suspects

Reasoning from the mount options, **not measured**:

1. **`discard` on `fast-meta`.** Inline discard adds work in the commit
   path. The usual trade for latency-sensitive mounts is `nodiscard` +
   periodic `fstrim`. This mount carries F1·F2·F3.
2. **`data=ordered` on `fast-meta`.** For small synchronous writes
   `data=journal` can be faster (one journal write instead of
   data-then-metadata ordering). Needs measuring, not assuming.
3. **Default journal size on `fast-meta`.** Unsized against a workload
   that is almost entirely journal commits.
4. **`-I 64k` stripe on `fast-meta`.** Chosen for bulk; metadata writes
   are far smaller than one stripe unit.
5. **ext4 at all.** Possibly wrong for both, for opposite reasons. Not
   investigated here.

## 4. Why this is cheap to resolve

The device ladder already exists
(`.gcp-build/perf/pprof-local-2026-12-14/diskfloor.py`) and measures
exactly the quantity in question — serial and parallel `fdatasync` rate.
Re-running it against two differently-provisioned LVs on the same host
answers 3.1-3.4 directly, without a cluster.

Known local figures (consumer CT1000P3PSSD8, **no PLP** — a different
device class from GCP Titanium local SSD, so these bound nothing on
GCP): 1 thread 180 `fdatasync`/s, 16 threads 1,605 (×8.93).

## 5. Related: the triple accounting on `fast-meta`

Raised with this finding. One logical write is recorded durably **three
times** on the same mount: intent (F1), Raft log (F2), composition (F3).

The natural question is whether these could collapse into one Raft
group. **They are not three Raft groups.** Verified topology:

| store | topology | authority |
|---|---|---|
| Raft log | per-shard Raft group (18 on 6 nodes) | **authoritative** |
| intent | per-shard stores (`flush_intent_stores()`, plural) | pre-commit staging |
| composition | **one per node** (`runtime.rs:2076`) | materialised view |
| chunk meta | node-local | physical layout, per-replica |

So there is already one Raft group per shard; merging groups is not the
lever. The redundancy is **multiple materialisations of one group's
content**:

- **Composition is already declared derivable.** `runtime.rs:2070-2072`,
  in the code's own words: *"multi-node deployments are safe because Raft
  re-replicates lost compositions via the under-replication scrub on
  restart."* Its durability is already optional in multi-node. The bound
  is `state_machine.rs:178` `ancient_cutoff_log_index` — past the
  eviction cutoff the deltas are gone and composition becomes the only
  record. So it needs **checkpoint** durability ahead of eviction, not
  per-write synchronous durability.
- **Intent has a job only until ADR-047 lands.** It exists because the
  ack precedes Raft commit. If LeaderSink moves the ack to `min_acks` on
  the log, a separate pre-commit durable store has no remaining role.
  That would take `fast-meta` from four stores to two.
- **chunk meta must NOT be replicated.** It maps
  `chunk_id → (device_id, offset, size, fragment_idx)` for *this node's*
  layout (ADR-022). Putting it in a Raft group would replicate every
  node's physical offsets to every other node — wrong by construction,
  and a write-amplification penalty for data no peer can use.

**So the answer to "one Raft group?" is: the log already is that group.**
The win is deleting materialisations, not merging groups — and two of the
four are already on paths that would remove them.

## 6. Asks

1. Split `provision_lvm_mount` into metadata and bulk variants, or take a
   tuning profile argument. Mechanical.
2. Measure 3.1-3.4 with `diskfloor.py` on two LVs before choosing values.
   **Do not tune from this document's reasoning.**
3. Decide whether ext4 is right for either mount (architect).
4. Record the §5 topology in ADR-049 — it is currently reconstructible
   only by reading four construction sites.

## 7. What this does not claim

No measurement was taken of either mount as provisioned. The claim is
narrow and verified: **the two mounts are provisioned identically by one
function**, and their workloads differ. Whether that costs anything, and
how much, is unmeasured.
