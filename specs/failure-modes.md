# Failure Modes — Kiseki

**Status**: Layer 5 — derived from Layers 1-4 interrogation.
**Last updated**: 2026-04-22. Added ADR-028 per-provider failure modes and ADR-029 block I/O failure modes.

Each failure mode has: description, blast radius, detection mechanism,
desired degradation, and severity.

Severity scale: **P0** (cluster-wide outage), **P1** (tenant-wide outage),
**P2** (shard/namespace scoped), **P3** (single component, limited impact).

---

## Infrastructure failures

### F-I1: System key manager quorum loss

| Field | Value |
|---|---|
| **Description** | Internal HA system key manager loses Raft quorum |
| **Blast radius** | Cluster-wide write outage. All chunk encryption blocked. |
| **Detection** | System key manager heartbeat / health check |
| **Degradation** | Reads continue using cached system DEKs (bounded TTL). Writes rejected with retriable error. A storage node that starts meanwhile gets no key and stays not ready (`I-K6`, ADR-003 "A node never goes back"). |
| **Recovery** | Restore system key manager quorum. No data loss if quorum restored before cache TTL expires. |
| **Severity** | **P0** |

### F-I2: Storage node failure

| Field | Value |
|---|---|
| **Description** | A storage node becomes permanently unreachable |
| **Blast radius** | Chunks on failed node's devices; Raft groups with members on this node |
| **Detection** | Heartbeat timeout, device health checks |
| **Degradation** | Chunk repair from EC parity or replicas. Raft groups re-elect if leader was on this node. Shards with members on this node have one fewer replica until replacement. |
| **Recovery** | Replace node. Rebalance chunk placement. Add new Raft member. |
| **Severity** | **P2-P3** (depends on how many shards/chunks affected) |

### F-I3: Network partition (fabric level)

| Field | Value |
|---|---|
| **Description** | Slingshot fabric partition isolates a subset of nodes |
| **Blast radius** | Raft groups split across the partition may lose quorum. Views on one side may stale. |
| **Detection** | Raft heartbeat failures, transport connection timeouts |
| **Degradation** | CP for writes: partitioned minority cannot write. Majority side continues. Reads from stale views continue with staleness warnings. |
| **Recovery** | Fabric repair. Partitioned nodes rejoin, catch up via Raft log replay. |
| **Severity** | **P1-P2** (depends on partition scope) |

### F-I4: Disk/device failure

| Field | Value |
|---|---|
| **Description** | Individual NVMe device fails in an affinity pool |
| **Blast radius** | Chunks with EC fragments or replicas on that device |
| **Detection** | Device health monitoring, I/O errors |
| **Degradation** | EC repair for affected chunks using surviving fragments/replicas. Pool operates at reduced redundancy until repair completes. |
| **Recovery** | Replace device. Rebalance and re-protect affected chunks. |
| **Severity** | **P3** |

### F-I5: Bitmap corruption on data device (ADR-029)

| Field | Value |
|---|---|
| **Description** | Allocation bitmap on a raw block device is corrupted (bit flip, partial write) |
| **Blast radius** | One device's chunks — space accounting incorrect for that device |
| **Detection** | Checksum mismatch on bitmap read (superblock carries bitmap checksum) |
| **Degradation** | Device marked degraded. Reads for existing chunks unaffected (chunk_meta in the chunk-metadata store, `<data_dir>/chunks/meta/`, is intact). New allocations on this device suspended. |
| **Recovery** | Rebuild bitmap from a `chunk_meta` reverse scan of the chunk-metadata store (`device_alloc` journal). All extents recorded in chunk metadata are marked allocated; all others freed. Automatic on detection. |
| **Severity** | **P3** |

### F-I6: Extent leak — blocks allocated but chunk_meta not written (ADR-029)

| Field | Value |
|---|---|
| **Description** | Blocks allocated in the bitmap and fsynced with the data write (`device.sync()`), but chunk_meta entry never written (crash between allocation and chunk write completion). Note the two live in different durability domains — bitmap on the device, chunk_meta in fjall — which is what makes the skew possible; `flush()` orders meta first so the surviving skew is this one (a reclaimable orphan) rather than a dangling pointer. |
| **Blast radius** | Wasted space on one device — orphan extents consume capacity but hold no valid data |
| **Detection** | Periodic scrub comparing bitmap allocations vs the chunk-metadata store's `chunk_meta` entries. Orphan extents have bitmap bits set but no corresponding `chunk_meta` record. |
| **Degradation** | Space waste only. No data loss. No read impact. |
| **Recovery** | Scrub frees orphan extents (clear bitmap bits, remove `device_alloc` journal entry). Scrub runs periodically (default: every 6 hours) and on device startup. |
| **Severity** | **P3** |

---

## Consensus failures

### F-C1: Raft leader loss (per shard)

| Field | Value |
|---|---|
| **Description** | Shard's Raft leader becomes unreachable |
| **Blast radius** | One shard — transient write unavailability during election |
| **Detection** | Raft heartbeat timeout |
| **Degradation** | New leader elected (seconds). In-flight uncommitted writes retried by Composition. Committed writes safe. Reads from views continue (stale during election). |
| **Recovery** | Automatic (Raft election). No operator action needed. |
| **Severity** | **P2** (transient) |

### F-C2: Raft quorum loss (per shard)

| Field | Value |
|---|---|
| **Description** | No majority of a shard's voters can be reached: two of three are away, or two of four |
| **Blast radius** | One shard — all namespaces in that shard lose write availability |
| **Detection** | Raft cannot form majority; write ack timeout |
| **Degradation** | Writes fail with retriable error. Views serve last-known state (potentially stale). No data loss for committed deltas. |
| **Recovery** | Restore at least one more member. If permanent loss: Raft reconfiguration (operator action). |
| **Severity** | **P2** |

### F-C3: Log corruption (per shard)

| Field | Value |
|---|---|
| **Description** | Shard's log cannot be replayed due to SSTable corruption |
| **Blast radius** | Catastrophic for the shard's compositions. All compositions in affected namespaces potentially unrecoverable from this shard. |
| **Detection** | Checksum failure on SSTable read, WAL checksum on replay |
| **Degradation** | Attempt repair from Raft replicas (other members may have uncorrupted copy). If all replicas corrupted: compositions are lost unless views have materialized state that can be used as a recovery point. |
| **Recovery** | Replay from uncorrupted replica. If no uncorrupted replica: partial recovery from materialized views (lossy). Operator-triggered integrity reconstruction (I-O5) with tenant key. |
| **Severity** | **P1** (potentially data loss) |

### F-C4: All three members of a shard are lost (`I-L18`)

| Field | Value |
|---|---|
| **Description** | The three nodes that are a shard's members lose their disks for good, before one of them was replaced. |
| **Blast radius** | The names, attributes and small objects of that shard. The chunks of its large objects may still be there, but nothing says any more which object they belong to. Other shards are not touched. |
| **Detection** | The shard has no leader and no node has a replica of it. Requests for its keys are answered with "unavailable", never with "not found" (I-N11). |
| **Degradation** | No read and no write of that shard's keys. |
| **Recovery** | None inside the cluster, and there is no backup (GH #715). The data comes from wherever the tenant has another copy. It is outside the failure model (axiom F2). An admin makes it less likely by draining a dead node soon, which gives its seats to others. |
| **Severity** | **P1** (data loss, one shard) |

*Today it cannot happen this way:* every node has every shard, so the names live as long as one node does. It can from Phase 32, step 18 on (decided 2027-01-02, not built).

---

## Key management failures

### F-K1: Tenant KMS temporarily unreachable

| Field | Value |
|---|---|
| **Description** | Tenant's external KMS is unreachable |
| **Blast radius** | One tenant — all operations for that tenant |
| **Detection** | KMS connection failure, unwrap timeout |
| **Degradation** | Cached KEK sustains operations within TTL. After TTL: reads and writes fail for that tenant. Other tenants unaffected. |
| **Recovery** | Restore KMS connectivity. Operations resume automatically when KMS is reachable, within 30 s. Meanwhile a node that has not opened all of the tenant's log frees no space of small objects and no orphans, of any tenant, and no system key can be retired (ADR-028, "As built", P9). |
| **Severity** | **P1** (tenant-scoped) after cache TTL |

### F-K2: Tenant KMS permanently lost

| Field | Value |
|---|---|
| **Description** | Tenant's KMS infrastructure destroyed, no backups |
| **Blast radius** | Total data loss for that tenant — all data is unreadable |
| **Detection** | Prolonged KMS unreachability, tenant admin reports |
| **Degradation** | None. This is unrecoverable by design (I-K11). |
| **Recovery** | None. Tenant is responsible for KMS backups. System-encrypted ciphertext remains on disk (under retention holds) but is permanently unreadable without tenant KEK. The tenant has to be shredded in Kiseki afterwards, by its admin or as break-glass (`I-K22`): until then the nodes free less, as under F-K1. |
| **Severity** | **P1** (tenant data loss — permanent) |

### F-K3: Key compromise — tenant KEK exposed

| Field | Value |
|---|---|
| **Description** | Attacker obtains a copy of a tenant KEK |
| **Blast radius** | All data encrypted under that KEK is potentially compromised |
| **Detection** | Out-of-band (audit, threat intel, tenant report) |
| **Degradation** | Immediate key rotation (epoch-based). Tenant admin triggers full re-encryption as admin action. Old KEK invalidated. As built (2027-01-02): the rotation gives a new KEK to what is stored from then on. The old KEK stays valid for older data, and nothing is sealed again: that part is not built, and is a future feature (GH #718). |
| **Recovery** | Full re-encryption with new KEK. As built (2027-01-02) there is none (GH #718). The remedy today is a new tenant: copy the data to it, and crypto-shred the old one. Incident response: audit log review, scope assessment. Crypto-shred old epoch keys after re-encryption completes. Where the tenant has a key of its own, its share cannot be renewed (ADR-028, "As built", P1): after a node was taken over, the tenant key group's half is what still protects the data. |
| **Severity** | **P1** (security incident) |

### F-K4: Key compromise — system master key exposed

| Field | Value |
|---|---|
| **Description** | Attacker obtains the system master key |
| **Blast radius** | The system layer of every object (ADR-003 `sys_key`). No DEK without the object secret. Combined with a tenant KEK: that tenant's data. Without it: no data, except confirming candidate plaintexts of chunks opted in to cross-tenant dedup (already declassified, `theorem.md` D12 (b)). |
| **Detection** | Out-of-band (security audit, intrusion detection) |
| **Degradation** | Master-key epoch rotation. Re-encryption of existing objects needs each object's secret, so it runs acting for each tenant (`I-K6`, `I-T4`). |
| **Recovery** | Rotate the master key; re-encrypt objects under the new epoch as tenants allow; retire the old epoch at explicit cutover. If the attacker also has a tenant KEK: rotate it and re-encrypt that tenant's data. |
| **Severity** | **P0** (security incident) |

### F-K1a: Vault provider — sealed or token expired (ADR-028)

| Field | Value |
|---|---|
| **Description** | Vault is sealed, storage backend offline, or auth token expired |
| **Blast radius** | One tenant using Vault provider |
| **Detection** | Wrap/unwrap returns 503 (sealed) or 403 (token expired) |
| **Degradation** | Cached keys sustain reads and writes within the TTL. Circuit breaker opens after 5 failures. |
| **Recovery** | Unseal Vault or refresh auth token. Circuit breaker half-open probe resumes. |
| **Severity** | **P1** (tenant-scoped) |

### F-K1b: KMIP provider — protocol or certificate failure (ADR-028)

| Field | Value |
|---|---|
| **Description** | KMIP server offline, protocol version incompatible, or client cert revoked |
| **Blast radius** | One tenant using KMIP provider |
| **Detection** | TTLV decode failure, connection refused, or TLS handshake error |
| **Degradation** | Cached KEK sustains reads within TTL. |
| **Recovery** | Restore KMIP server or renew client certificate. |
| **Severity** | **P1** (tenant-scoped) |

### F-K1c: AWS KMS — rate limit or region outage (ADR-028)

| Field | Value |
|---|---|
| **Description** | AWS KMS ThrottlingException, region unavailable, or IAM role expired |
| **Blast radius** | One tenant using AWS KMS provider |
| **Detection** | HTTP 429 (throttle) or 503 (region). IAM: 403. |
| **Degradation** | Cached object secrets sustain reads within TTL. Rate limiting triggers backoff. |
| **Recovery** | Wait for rate limit reset, region recovery, or IAM role refresh. |
| **Severity** | **P1** (tenant-scoped) |

### F-K1d: PKCS#11 — HSM disconnect or PIN lockout (ADR-028)

| Field | Value |
|---|---|
| **Description** | HSM device disconnected, session expired, or PIN lockout after failed attempts |
| **Blast radius** | One tenant using PKCS#11 provider |
| **Detection** | C_WrapKey/C_UnwrapKey returns CKR_TOKEN_NOT_PRESENT or CKR_PIN_LOCKED |
| **Degradation** | Cached object secrets sustain reads within TTL. No fallback for PIN lockout. |
| **Recovery** | Reconnect HSM or reset PIN via HSM admin console (out-of-band). |
| **Severity** | **P1** (tenant-scoped) |

---

## Data path failures

### F-D1: Protocol gateway crash

| Field | Value |
|---|---|
| **Description** | Gateway process crashes or is killed |
| **Blast radius** | One tenant's clients on that protocol lose connection |
| **Detection** | Liveness probe, client connection loss |
| **Degradation** | Restart gateway. Clients reconnect. NFS state (opens, locks) lost — clients re-establish. In-flight uncommitted writes lost. Committed writes safe. |
| **Recovery** | Automatic restart. No data loss for committed writes. |
| **Severity** | **P3** |

### F-D2: Native client crash

| Field | Value |
|---|---|
| **Description** | Workload process crashes (takes native client with it) |
| **Blast radius** | One workload's in-flight operations |
| **Detection** | Connection loss at Chunk Storage / Log |
| **Degradation** | Uncommitted writes lost. Committed writes safe. No cluster impact. |
| **Recovery** | Workload restarts, native client re-initializes, rediscovers, resumes. |
| **Severity** | **P3** |

### F-D3: Stream processor falls behind (staleness violation)

| Field | Value |
|---|---|
| **Description** | Stream processor cannot keep up with delta production rate |
| **Blast radius** | One view becomes stale beyond its configured bound |
| **Detection** | Watermark lag exceeds staleness bound |
| **Degradation** | Reads from stale view may include staleness warning header. Alerts to cluster admin (view stalled) and tenant admin (data stale). |
| **Recovery** | Stream processor catches up when load decreases. If persistently behind: scale stream processor resources or relax staleness bound. |
| **Severity** | **P2** |

### F-D4: Compaction storm

| Field | Value |
|---|---|
| **Description** | Background compaction cannot keep up with write rate |
| **Blast radius** | One shard — read amplification grows, tail latency increases |
| **Detection** | SSTable count per shard exceeds threshold |
| **Degradation** | Back-pressure on writes (increased write latency). DeltaFS empirically confirmed this is the tail-latency-defining failure mode for LSM systems. |
| **Recovery** | Write rate decreases or compaction resources increase. Admin-triggered compaction may help. Worst case: temporary write throttling. |
| **Severity** | **P2** |

### F-D5: Chunk loss — unrecoverable

| Field | Value |
|---|---|
| **Description** | EC parity insufficient to recover a lost chunk |
| **Blast radius** | All compositions referencing that chunk |
| **Detection** | EC verification failure during read or scrub |
| **Degradation** | Affected compositions have gaps. Reads for the lost byte range fail. Other byte ranges in the same composition may still be readable. |
| **Recovery** | Data loss acknowledged. If the data exists in another composition (dedup): recoverable from there. Otherwise: permanent loss. |
| **Severity** | **P2** (data loss — localized) |

### F-D6: Peer unreachable during cross-node write (Phase 16a)

| Field | Value |
|---|---|
| **Description** | Leader's `PutFragment` fan-out can't reach enough peers to satisfy `min_acks` (default 2-of-3 for Replication-3). |
| **Blast radius** | Single write call fails; cluster as a whole continues serving. |
| **Detection** | `ChunkError::QuorumLost { acks, required }` mapped to `RetriableError::ShardUnavailable` → S3 503 / NFS4ERR_DELAY with retry-after. `kiseki_fabric_quorum_lost_total` counter increments. |
| **Degradation** | Write rejected; client retries with backoff. Reads of already-durable chunks unaffected. |
| **Recovery** | Peer comes back → automatic. 16b's repair scrub re-replicates anything that landed degraded during the window. |
| **Severity** | **P3** (transient write rejection; no data loss) |

### F-D7: Leader crash mid-write — orphan fragment window (Phase 16a)

| Field | Value |
|---|---|
| **Description** | Leader fans out fragments via `PutFragment`, then crashes before the `CombinedProposal` commits to Raft. Fragments are durable on 2-of-3 peers but no `cluster_chunk_state` entry exists referring to them. |
| **Blast radius** | Wasted local storage on the receiving peers until cleanup. |
| **Detection** | Each node remembers since when no row has named a chunk that it holds, and looks every 10 minutes (ADR-030, amendment of 2026-12-30). 24 h of that make an orphan; to be asked for by a write or an open upload begins them anew, and so does a restart. Before anything is freed, each shard has decided on every write from before the search (ADR-030, "A write that comes late"), also on one that a node brings back later. |
| **Degradation** | None — the write itself never acked the client (no Raft commit). Storage usage temporarily inflated. |
| **Recovery** | The node frees them; metric `kiseki_orphan_chunks_freed_total`. |
| **Severity** | **P3** (storage waste). Freeing one that a late write still names would be a P1 (`I-C2`); that is what the decision before it is for. |

### F-D8: Cross-stream Raft-vs-fabric ordering race (Phase 16a, D-10)

| Field | Value |
|---|---|
| **Description** | Composition delta + `cluster_chunk_state` arrive on a follower via Raft *before* the corresponding fragment arrives via `PutFragment`. A concurrent read on that follower finds the chunk absent locally. |
| **Blast radius** | Single read on the slow follower. |
| **Detection** | Local `ChunkStore.read_chunk` returns `NotFound` despite `cluster_chunk_state` reporting the chunk as durable. |
| **Degradation** | None — `ClusteredChunkStore.read_chunk` falls back to `GetFragment` against any peer in the placement list. The kernel sees a slightly slower read, not an error. |
| **Recovery** | Self-healing — fabric fan-out from the leader catches up within the `put_timeout` window (5s). |
| **Severity** | **P4** (latency hiccup; no failure) |

---

## Operational failures

### F-O1: Control plane unavailability

| Field | Value |
|---|---|
| **Description** | Control Plane service is down |
| **Blast radius** | No new tenants, namespaces, policy changes, or placement decisions |
| **Detection** | Health check, API unavailability |
| **Degradation** | Reads continue with cached config for a few seconds, and what makes something is refused at once (see F-O8). Quota enforcement approximate. Federation config sync stalls. |
| **Recovery** | Restore Control Plane. Reconcile quota drift. Resume federation sync. |
| **Severity** | **P1** (management outage; the data path stops within seconds, as in F-O8) |

### F-O2: Shard split failure during high write load

| Field | Value |
|---|---|
| **Description** | Shard at hard ceiling, split in progress, high write rate |
| **Blast radius** | Writes to the splitting shard experience latency bump (buffered) |
| **Detection** | Split duration monitoring, write latency metrics |
| **Degradation** | Writes buffered during split. Brief latency increase. No data loss. |
| **Recovery** | Split completes. Write buffering drains. Normal latency resumes. |
| **Severity** | **P3** (transient) |

### F-O3: Federation peer unreachable

| Field | Value |
|---|---|
| **Description** | Async replication to/from a federated site fails |
| **Blast radius** | Cross-site config sync stalls. Data replication falls behind. |
| **Detection** | Replication lag monitoring, peer heartbeat |
| **Degradation** | Local site continues independently. Async replication catches up when peer is reachable. Data residency constraints remain enforced locally. |
| **Recovery** | Restore connectivity. Replication resumes and catches up. |
| **Severity** | **P2** |

### F-O4: Drain interrupted mid-flight (ADR-035, spec-only)

| Field | Value |
|---|---|
| **Description** | Drain orchestrator crashes, network partitions, or operator cancels partway through a node drain. Some shards have completed voter replacement; others are in mid-promotion or have not started. |
| **Blast radius** | One node — leader/voter placements may be partially shifted. RF=3 is preserved at every observable state because voter replacement is "add new + catch up + promote + remove old" sequenced (I-N3). |
| **Detection** | Drain orchestrator heartbeat absence; cluster admin observes `Draining` state with stalled progress; audit log shows incomplete transition. |
| **Degradation** | The node remains in `Draining` state. Cluster operates correctly under the partial placement. Reads and writes proceed. New leader assignments avoid the draining node (I-N2). |
| **Recovery** | Restart drain orchestrator: it resumes per-shard from the persisted state (which voters are pending promotion, which have not started). Or: operator cancels drain (I-N7) and the node returns to Active; completed voter replacements are not rolled back. |
| **Severity** | **P3** (transient; correctness preserved) |

### F-O5: Drain refused — RF cannot be maintained (ADR-035, spec-only)

| Field | Value |
|---|---|
| **Description** | Operator requests `DrainNode(X)` on a cluster where completing the drain would leave at least one shard with insufficient surviving voters to satisfy RF=3 (I-N3, I-N4). |
| **Blast radius** | None — the request is refused before any state change. |
| **Detection** | Up-front validation in the control plane checks every shard's voter set against the post-drain node count. |
| **Degradation** | The drain is rejected with `DrainRefused: insufficient capacity to maintain RF=N`. Node X stays in `Active`. |
| **Recovery** | Operator adds a replacement node first, then re-issues the drain. The audit log records both the refusal and the eventual successful drain (I-N6). |
| **Severity** | **P3** (operator workflow — no data path impact) |

### F-O6: Merge / split race on the same shard (ADR-033, ADR-034)

| Field | Value |
|---|---|
| **Description** | A shard becomes simultaneously eligible for both merge (utilization low for merge interval) and split (one of the I-L6 ceilings exceeds threshold), or two competing operations arrive at the orchestrator near the same time (e.g., split fires from a write spike while a merge is mid-execution). |
| **Blast radius** | One shard — risk of inconsistent shard state if both proceed. Mitigated by ordering rule below. |
| **Detection** | Orchestrator pre-check: any in-flight membership operation on the candidate shard. |
| **Degradation** | Ordering rule: the one that the control plane has reserved first wins, and the other is refused ("being split or merged"). It may be asked for again after the first is done. |
| **Recovery** | Automatic — orchestrator re-evaluates after the winning operation completes. Periodic scan re-checks merge eligibility on stable shards. |
| **Severity** | **P3** (transient; correctness preserved by ordering rule) |

### F-O7: Node added during in-flight namespace operations (ADR-033, spec-only)

| Field | Value |
|---|---|
| **Description** | Cluster admin adds a new node while a namespace has an in-flight split (from a ceiling trigger) or while a ratio-floor split is pending evaluation. The freshly added node could have been used as a placement target for the in-flight split's voter set. |
| **Blast radius** | Placement quality of in-flight operations — newly added node is initially under-utilized. No correctness impact. |
| **Detection** | Control plane observes node-add event during ongoing membership changes. |
| **Degradation** | In-flight operations complete with their pre-add placement (best-effort round-robin used the node count at the time of decision). The ratio floor evaluator (I-L11) re-runs after the node-add and may trigger additional splits to redistribute load onto the new node. |
| **Recovery** | Automatic via I-L11 re-evaluation. Operator may also trigger explicit rebalance (out of scope for ADR-033). |
| **Severity** | **P3** (placement quality only) |

### F-O8: Control plane Raft quorum loss (ADV-033-4)

| Field | Value |
|---|---|
| **Description** | The control plane's Raft group (which stores namespace shard maps, node records, and drain progress) loses quorum. All topology mutations are blocked: no namespace creation, no shard split/merge map updates, no drain initiation/completion, no `GetNamespaceShardMap` responses. |
| **Blast radius** | Topology management, and with it whatever makes something: a new object takes on the rights that its namespace hands down, for good, so a node asks the control plane for them first (ADR-059 D7, 2026-12-28; `mkdir`, creates over POSIX and conditional PUTs had to before). Every PUT is refused with 503, an overwrite too. Reads continue for as long as the namespace lets a node answer without asking (I-CS2: 5 s unless it is set otherwise), then they are refused with 503 too: a node could be cut off alone, and would answer from what is long gone. Until 2026-12-28 this row said that the data path is unaffected, which I-CS2 had ended before. Data shards have their own Raft groups and lose nothing. |
| **Detection** | Control plane health check. `GetNamespaceShardMap` RPCs time out; drain progress stalls; `CreateNamespace` returns error. |
| **Degradation** | As above; an election that takes longer than a request waits (1 s) is felt as 503, which clients try again. Topology mutations queued until quorum restored. Splits that fire during the outage cannot update the shard map — new Raft groups are not committed. In-progress drains stall (no voter replacements committed). Namespace creations fail. |
| **Recovery** | Restore control plane Raft quorum. Queued mutations resume. No data loss. Production clusters should size the control plane Raft group at 5 voters (not 3) to survive 2 simultaneous failures. |
| **Severity** | **P1** (topology management blocked; no PUTs, and after seconds no reads; nothing is lost) |

### F-O9: A merge that cannot begin, or is stopped half way (ADR-034 §2a)

| Field | Value |
|---|---|
| **Description** | The upper shard is not led or has too few voters when the merge should begin; or it loses its majority after the lower shard is cut. |
| **Blast radius** | Before the cut: none, the merge is given up. After the cut: the keys of the lower shard take no write until the upper shard has a majority again. |
| **Detection** | `ListShards`, and the log line and audit record of the outcome. |
| **Degradation** | Writes to the lower shard's keys wait, and are refused with a retriable error after the gateway's wait. No acknowledged write is lost. |
| **Recovery** | Automatic. The leader of the lower shard gives the merge up 30 s after it learned of it, or 2 s after the begin if the cut has not come. After the cut the merge goes on when the upper shard has its majority back. |
| **Severity** | **P3** before the cut, **P2** after it |

### F-O10: A node joins while another one is dead (ADR-035, `I-N9`, `I-N10`)

| Field | Value |
|---|---|
| **Description** | An admin adds a node to replace a dead one, or a node dies while one joins. |
| **Blast radius** | None for data. In a cluster of three the control plane has two of its three voters and cannot lose another one. |
| **Detection** | `node add` names the members that do not answer, and `kiseki-admin nodes` will show who votes. |
| **Degradation** | The new node learns and can become `Active`. It gets no vote in the control plane or the audit log while that would leave no majority without it: four voters need three, and the dead one and a new one that fails would be two. |
| **Recovery** | The admin drains the dead node. Its vote then goes to the new node in one change, and its seats and chunks are built up there. If the new node is the one that failed: `node add cancel`. |
| **Severity** | **P3** |

*Today* no node can be added to a production cluster. Decided 2027-01-02, not built (Phase 32, steps 7 and 19).

---

## Crypto-specific failures

### F-X1: Crypto-shred incomplete (cached key survives)

| Field | Value |
|---|---|
| **Description** | Tenant KEK destroyed in KMS, but cached copy exists in gateway/client memory |
| **Blast radius** | Data accessible from cached key until cache TTL expires |
| **Detection** | Essentially undetectable in real-time |
| **Degradation** | Bounded by cache TTL. After TTL: all cached copies expire. |
| **Mitigation** | Short cache TTLs. Explicit invalidation propagation on crypto-shred. Audit logs of key-material lifecycle. |
| **Severity** | **P2** (bounded window) |

### F-X2: Algorithm deprecation

| Field | Value |
|---|---|
| **Description** | An encryption algorithm in use becomes unsafe (CVE, NIST advisory) |
| **Blast radius** | All data encrypted with the deprecated algorithm |
| **Detection** | External (NIST, CVE database, security advisory) |
| **Degradation** | Envelope format carries algorithm identifiers. System supports multiple algorithms concurrently during migration. **Caveat**: this holds for the wire format (`kiseki.v1.Envelope.algorithm`) but NOT for the on-disk Rust `Envelope`, which omits the field — an at-rest swap would have to key off `CHUNK_RECORD_SCHEMA_VERSION`. See `docs/secure/model.md#post-quantum-posture`. |
| **Mitigation** | Background re-encryption to new algorithm. Epoch-based migration. |
| **Recovery** | Full re-encryption. Old-algorithm data replaced over time. |
| **Severity** | **P1** (security, but migration is possible due to crypto-agility) |

### F-X3: Replay attack on encrypted log

| Field | Value |
|---|---|
| **Description** | Attacker replays captured encrypted deltas |
| **Blast radius** | Depends on whether AEAD binds to log position/nonce |
| **Detection** | Sequence number enforcement; AEAD with monotonic nonces |
| **Mitigation** | AEAD nonces tied to log position (sequence_number). Replayed delta has wrong position → authentication fails. |
| **Severity** | **P3** (mitigated by design) |

---

## Workflow advisory failures (ADR-020)

### F-ADV-1: Advisory subsystem outage

| Field | Value |
|---|---|
| **Description** | The Workflow Advisory subsystem becomes unresponsive (crash, overload, network partition to the advisory runtime) on one or more serving nodes. |
| **Blast radius** | Steering quality only. Clients observe `advisory_unavailable` on hint submission and lose telemetry feedback for affected workflows. No data-path operation is blocked, delayed, or reordered (I-WA2). |
| **Detection** | Health probes on the advisory runtime; advisory-channel heartbeats from clients; declare/hint error rate. |
| **Degradation** | In-flight data-path operations succeed with full correctness. New DeclareWorkflow calls return `advisory_unavailable`; native clients fall back to pattern-inference (pre-existing behavior) for prefetch and access-pattern heuristics. |
| **Recovery** | Restart the advisory runtime. Clients redeclare. Prior workflow state is ephemeral and not recovered. |
| **Severity** | **P2** (scoped to advisory steering quality; no correctness or durability impact) |

### F-ADV-2: Advisory audit storm

| Field | Value |
|---|---|
| **Description** | A misbehaving or malicious workload submits hints at or near its budget, with a high rejection rate, driving audit-event volume toward the tenant audit shard's capacity. |
| **Blast radius** | Tenant audit shard throughput and the I-L4 / I-A4 GC-consumer relationship. It holds back no GC of the data (I-A5). |
| **Detection** | Audit write rate per tenant; advisory-audit backpressure counters. |
| **Degradation** | I-WA8 batching/sampling for `hint-accepted` and `hint-throttled` reduces steady-state volume. Records for which there is no room any more leave a documented gap (I-A8, I-NG7), or the operation is refused for a tenant in backpressure mode. Budget reductions via control plane reduce the offending workload's hint rate. |
| **Recovery** | Tenant admin or automated policy narrows the offending workload's `hints_per_sec`. Audit shard catches up. |
| **Severity** | **P2** (tenant-scoped; bounded by the room that records may take) |

---

## Client-side cache failures (ADR-031)

### F-CC1: Client crash leaves plaintext on NVMe

| Field | Value |
|---|---|
| **Description** | Client process crash (SIGKILL, OOM kill, kernel panic) skips the clean exit wipe path. The files of its pool stay on the local NVMe. Since G68 (2026-12-31) a mount seals them under a key that was only in its memory, so they say nothing any more; the rest of this entry is of the plaintext pool that was planned before. |
| **Blast radius** | Single compute node, single tenant's cached data. Plaintext is file-permission protected (0600) but not zeroized. |
| **Detection** | Next kiseki process start: orphan scavenger detects pool with no live flock holder. `kiseki-cache-scrub` service detects orphaned pools on node boot and every 60s. |
| **Degradation** | Plaintext persists until scavenger or scrub service runs. No data-path impact — canonical data unaffected. |
| **Recovery** | Scavenger or scrub service wipes orphaned pool (zeroize + delete). For stronger guarantees, use OPAL/SED NVMe with per-boot key rotation. |
| **Severity** | **P3** |

### F-CC2: L2 NVMe corruption serves bad data

| Field | Value |
|---|---|
| **Description** | Bit-flip or filesystem error corrupts an L2 chunk file. Client serves corrupted plaintext. |
| **Blast radius** | Single client process, single chunk read. |
| **Detection** | CRC32 trailer verification on every L2 read (I-CC13). |
| **Degradation** | CRC mismatch → bypass to canonical, delete corrupt L2 entry (I-CC7). Transparent to caller. |
| **Recovery** | Automatic: chunk re-fetched from canonical on next access. |
| **Severity** | **P3** |

### F-CC3: Crypto-shred with cached plaintext

| Field | Value |
|---|---|
| **Description** | Tenant admin destroys KEK (crypto-shred) while clients have decrypted plaintext in cache. Cached data must be wiped but detection is not instantaneous. |
| **Blast radius** | All client processes for the shredded tenant on all compute nodes. |
| **Detection** | Periodic key health check (default 30s), advisory channel notification, or KMS error on next operation. Unreachability falls through to disconnect timer wipe (I-CC6). |
| **Degradation** | Cached plaintext may be served for up to `key_health_interval` (default 30s) after the shred event by a connected client, and for up to `max_disconnect_seconds` (default 300s) by one that is cut off (G46). After detection: immediate wipe with zeroize. What a mount keeps on a disk goes by forgetting the key under which it is sealed (ADR-031 §12 K11). |
| **Recovery** | Automatic: cache wiped on detection. No recovery action needed — data is intentionally destroyed. |
| **Severity** | **P1** (tenant-wide, time-bounded: 30s by default for a connected client, 300s for one that is cut off) |

### F-CC4: Staging exhausts compute-node NVMe

| Field | Value |
|---|---|
| **Description** | Multiple concurrent staging requests from Slurm prolog fill the compute-node NVMe hosting `$KISEKI_CACHE_DIR`, impacting other applications using local scratch. |
| **Blast radius** | Single compute node, all processes using local NVMe (not just Kiseki). |
| **Detection** | Per-node capacity check (`max_node_cache_bytes`, default 80% of filesystem). Disk-pressure backstop at 90% utilization. |
| **Degradation** | Staging rejected with `CacheCapacityExceeded` when node limit reached. Existing cached data remains servable. Other applications' NVMe use is protected by the 80%/90% limits. |
| **Recovery** | Release staged datasets (`kiseki-client stage --release`). Reduce `max_cache_bytes` per process or `max_node_cache_bytes` per node via policy. |
| **Severity** | **P3** |

---

## Native gateway data service failures (ADR-042 — in design)

### F-NG1: Cert SAN / payload tenant_id mismatch

| Field | Value |
|---|---|
| **Description** | A native gRPC request arrives whose payload `tenant_id` does not match the SAN URI tenant in the client cert (I-NG1). |
| **Blast radius** | The single rejected request. No state mutation. |
| **Detection** | Proto-handler boundary check before any gateway work runs. |
| **Degradation** | Request rejected with `PermissionDenied`. A security-failure audit event is emitted with the SAN, the claimed payload tenant, and the timestamp so operators can trace forgery attempts. |
| **Recovery** | None needed; the request never executed. |
| **Severity** | **P3** (per-request; cumulative pattern raises severity for the operator's threat model) |

### F-NG2: Streaming write interrupted before CommitStream

| Field | Value |
|---|---|
| **Description** | A native object streaming Write transmits N MiB but the connection drops, the client crashes, or the leader changes before `CommitStream` is called (I-NG2). |
| **Blast radius** | Server-side staging buffer for that one stream — bounded by the per-stream cap (64 MiB). |
| **Detection** | Stream end-of-data without `CommitStream`; idempotency-key dedup window timer. |
| **Degradation** | The partial state is never visible to readers. Server-side buffer is reclaimed within the 5-min idempotency dedup window. Concurrent reads of the target name see the pre-write state. |
| **Recovery** | Client retries with the same idempotency key (within the window) → fresh stream, original outcome surface; or with a new key → fresh write. |
| **Severity** | **P3** (per-stream, bounded blast radius) |

### F-NG3: Streaming write interrupted by leader change

| Field | Value |
|---|---|
| **Description** | A native streaming Write is in progress when the namespace's shard leader changes mid-stream. Writes accepted by the old leader but not yet committed to the Raft log are not durable. |
| **Blast radius** | All in-flight streams targeting the affected shard. |
| **Detection** | The new leader has no record of the pre-`CommitStream` state; the client receives `Aborted{leader_changed}` on the next stream frame. |
| **Degradation** | Per I-NG2, no partial state is visible. Per I-NG8, the client refreshes topology and retries against the new leader. The retry uses the same `idempotency_key` so a subsequent successful write commits exactly once. |
| **Recovery** | Client-side topology refresh + automatic retry via the hybrid leader routing (I-NG8). |
| **Severity** | **P3** (transparent to the caller after retry; observability via `kiseki_native_leader_change_retries_total`) |

### F-NG4: Lease holder crash without ReleaseLease

| Field | Value |
|---|---|
| **Description** | A native POSIX client holding an exclusive Write lease on a file (I-NG10) crashes, exits without `ReleaseFileLease`, or partitions away from the cluster before the next `RenewFileLease`. |
| **Blast radius** | The one file under lease. Other files in the same namespace continue to operate. |
| **Detection** | Lease TTL (default 30 s) expires without renewal, in the time of the file's shard. |
| **Degradation** | What was written under the dead lease and not stored is refused once another lease was granted. Subsequent `AcquireLease` from any client succeeds after expiry. The file's last-fsync'd state remains visible. |
| **Recovery** | Automatic on TTL expiry. Operator can also force-revoke via the admin RPC (out of ADR-042 scope; deferred). |
| **Severity** | **P3** (single-inode, bounded by TTL) |

### F-NG5: No keys for a sealed read

| Field | Value |
|---|---|
| **Description** | A client asks for a sealed read (`ReadSealed`, ADR-042 §10.1), and the node cannot make the keys: it has not got the tenant's key from the keyservers, or cannot tell whether the bucket is in TrustedCompute mode. |
| **Blast radius** | The reads of that tenant at that node, those in ServerOnly mode too if the tenant's key is missing. |
| **Detection** | The node answers `UNAVAILABLE`, or `FAILED_PRECONDITION` where the mode is off. |
| **Degradation** | `kiseki-client get --decrypt-here` asks again for 60 s after `UNAVAILABLE`, and then ends with an error. It does not turn to a read that the server decrypts. |
| **Recovery** | Bring the keyservers, or the node's connection to the control plane, back. |
| **Severity** | **P2** (read-path outage for the tenant until the keyservers are reachable; durability and confidentiality are preserved) |

### F-NG6: Idempotency key collision across tenants

| Field | Value |
|---|---|
| **Description** | Two clients in different tenants happen to pick the same opaque `idempotency_key` (e.g., `"retry-001"`). Server dedup must NOT cross tenants. |
| **Blast radius** | None if dedup is correctly keyed; cross-tenant data leak if not (security-critical). |
| **Detection** | Audit event review; would surface as a Read returning a different tenant's composition_id. |
| **Degradation** | Server's dedup map is keyed by `(tenant_id, namespace_id, idempotency_key)` (I-NG5), so the collision is impossible by construction. The proto request validation (I-NG1) ensures `tenant_id` is bound to the cert SAN. |
| **Recovery** | None needed; the design prevents the failure. |
| **Severity** | **P0 if the dedup key were tenant-blind** (cross-tenant leak); **N/A** in the spec'd design. |

### F-NG7: Native traffic starves data-port heartbeats

| Field | Value |
|---|---|
| **Description** | The data-path gRPC server hosts `GatewayDataService` alongside `LogService`, `KeyManagerService`, etc. (A-NG9). High native traffic could in theory starve Raft heartbeats sharing the same HTTP/2 connection. |
| **Blast radius** | Cluster-wide if Raft heartbeats are missed long enough to trigger spurious elections. |
| **Detection** | `kiseki_raft_heartbeat_latency_seconds` p99 alarm; spurious-election counter. |
| **Degradation** | Tonic per-service queue isolation + HTTP/2 flow-control windows (16 MiB stream / 32 MiB connection) bound the worst-case starvation. If the alarm fires in production, the operator's mitigation is to move heartbeat-critical services (raft, keymanager) to a separate port via configuration. |
| **Recovery** | Configurable: per-service port allocation (deferred ADR; A-NG9 risk acknowledgment). |
| **Severity** | **P2** if it manifests; **P3** in steady-state (mitigated by isolation defaults) |

### F-NG8: Long-running stream's cert is revoked mid-flight

| Field | Value |
|---|---|
| **Description** | A native streaming Write or long-lived POSIX-handle session is in progress when the cluster CRL is updated to revoke the client's cert (A-NG17). |
| **Blast radius** | The single stream / handle. Subsequent ops from the same client are rejected at session establishment. |
| **Detection** | Server-side periodic cert re-validation (`KISEKI_CERT_REVAL_INTERVAL_MS`, default 60 s); on revocation match, the stream is torn down. |
| **Degradation** | Stream torn down with `Unauthenticated{reason=cert_revoked}`. Partial-stream state reclaimed via the idempotency-key dedup window (per F-NG2). No commit-on-close visibility leak (per I-NG2). Cert-rotation (vs revocation) is handled by clients re-establishing the channel with the new cert; in-flight streams under the old cert continue until completion or detection at the next reval cycle. |
| **Recovery** | Client retries with the new cert (idempotency_key dedup ensures retries are safe per A-NG10). |
| **Severity** | **P3** (per-stream blast, bounded by reval interval) |

### F-NG9: Clock skew exceeds tolerance breaks lease arithmetic

| Field | Value |
|---|---|
| **Description** | Clock skew between client and server exceeds the 5-second tolerance assumed by A-NG18 / I-T1-T2. Lease TTL arithmetic, idempotency dedup window, and topology-version comparison can all misbehave. |
| **Blast radius** | Single client (clock-skewed). Other clients with synced clocks are unaffected. |
| **Detection** | Between nodes: every 10 s each node asks the others for their time and shows the difference in `kiseki_clock_skew_seconds`; `kiseki_clock_unsync` is 1 on a node that differs from most others by more than 0.5 s (`I-T6`). A client's clock is not compared. |
| **Degradation** | A skewed-fast client may believe its lease has more time than the server thinks; renewals arrive after server-side expiry → spurious `LeaseFenced` rejections on writes. A skewed-slow client may renew too late → lease expires server-side, fencing token bumped, old lease rejected. The fencing-token mechanism (I-NG12) preserves correctness; only the affected client experiences elevated retry rates. |
| **Recovery** | NTP / chrony fix on the client; cluster admin alerted via clock-skew alarm. |
| **Severity** | **P3** (single-client; correctness preserved by fencing) |

### F-NG10: Forwarded append — the forwarding node fails on the way

| Field | Value |
|---|---|
| **Description** | The client's request goes to node-X, which does not lead the shard and forwards the append to the leader, node-Y (I-NG8). Node-X crashes between (a) confirming commit on node-Y and (b) returning the response to the client. |
| **Blast radius** | The single in-flight request. Client doesn't know if the write committed. |
| **Detection** | Client's gRPC call fails with `Unavailable` on node-X's connection. |
| **Degradation** | Per A-NG20, node-X either confirms the commit and answers, or says that it failed or that the outcome is unknown. If node-X dies in between, the client retries with topology refresh; the same idempotency_key (I-NG5) deduplicates against any commit that did land on node-Y, so the caller sees exactly-once semantics. |
| **Recovery** | Client retry via the topology-version refresh path. |
| **Severity** | **P3** (transparent to the caller after retry) |

### F-NG12: Multi-chunk PUT — partial chunk failure across shards

| Field | Value |
|---|---|
| **Description** | A `PutObjectStream` / `PutPart` whose payload spans multiple chunks (across multiple shards via rendezvous-hash placement) succeeds on N of M chunks; the (N+1)th fails (shard quorum loss, timeout, etc.). Resolves gate-1 F-C2. |
| **Blast radius** | The single PUT. Successful chunks orphan with refcount=1 (no composition reference). |
| **Detection** | `CommitStream` returns `Aborted{partial_chunk_failure, succeeded=N, total=M}`. Metric `kiseki_native_put_partial_chunk_failure_total{tenant}` increments. |
| **Degradation** | Reader visibility unaffected — composition is never created (preserves I-NG2). Storage cost: orphaned chunks for up to 24 h until each node frees its own (F-D7). |
| **Recovery** | Client retries via the idempotency_key path (A-NG10): same key dedups to the original Aborted outcome (or fresh attempt). Operator-side: nothing to do (F-D7). |
| **Severity** | **P3** (per-PUT, bounded blast; client-visible via the typed Aborted code) |

### F-NG13: TrustedCompute multi-chunk Read latency cliff

| Field | Value |
|---|---|
| **Description** | Ruled out by the design since 2027-01-01 (G70): a sealed read has the keys in its answer, so a read of many chunks needs no round trip for each (gate-1 F-H2). |
| **Blast radius** | Per-Read latency on TrustedCompute namespaces. |
| **Detection** | Per-op p99 latency vs ServerOnly mode for the same payload size. |
| **Degradation** | None as built. It is kept here because a binding over RDMA will need the keys apart from the pieces (ADR-042 §10.1 B4). |
| **Recovery** | Whoever builds that asks for the keys of many pieces at once. |
| **Severity** | **P2 if regressed** — TrustedCompute would become slower than ServerOnly, defeating the mode |

### F-NG14: Binding-selection startup-probe failure

| Field | Value |
|---|---|
| **Description** | A native binding's startup probe (ADR-042 §3.1) fails because of a transient cause: dlopen contention on a heavily loaded host, `/sys/class/infiniband` masked in a container, libfabric `fi_getinfo()` hang, or an operator-pinned binding whose system .so isn't installed. |
| **Blast radius** | Single binding — that binding self-disqualifies and the runtime falls through to the next-best `Available` binding. Server starts. If ALL bindings fail probe, the server exits with code 3. |
| **Detection** | `kiseki_native_binding_probe_duration_seconds{binding}` histogram + `kiseki_native_binding_handshake_failures_total{binding, reason}` (e.g. `dlopen_failed` for path/perms-rejected libraries). Startup banner enumerates every binding's outcome. |
| **Degradation** | Operators don't get the optimal binding for their hardware, but throughput falls back gracefully to a slower binding (gRPC always works as the worst-case fallback). |
| **Recovery** | Operator restarts the kiseki-server process after fixing the transient cause (install missing system lib, raise `KISEKI_NATIVE_PROBE_TIMEOUT_MS`, fix path-validation perms). The §3.4 listener-crash backoff-restart path doesn't trigger here — startup probe is one-shot. |
| **Severity** | **P3** (single-binding impact; bounded fallback; observable in startup banner) |

### F-NG15: RDMA QP-cleanup leak under churn

| Field | Value |
|---|---|
| **Description** | An RDMA binding's per-binding hard-close discipline (ADR-042 §3.2.2) skips a cleanup step (e.g. forgot `ibv_dereg_mr` between `ibv_destroy_qp` and process exit), leaking kernel resources (memory regions stay pinned, QP slots stay allocated). On a node that cycles bindings many times in a session (operator iteration during deployment, listener-crash restart loop), the leak accumulates until NIC limits are hit. |
| **Blast radius** | Single node — that node loses its RDMA capacity. Other nodes unaffected; topology routes around. |
| **Detection** | Periodic `ibv_devinfo` (or libfabric provider equivalent) MR/QP counter reading vs baseline. Phase 9–10 implementer 1000-close-cycle stress test catches before release. |
| **Degradation** | Node loses ability to spawn new RDMA listener; existing connections continue. Other bindings on the same node (TCP-framed, gRPC) unaffected. |
| **Recovery** | Restart the kiseki-server process to release leaked kernel resources. If kernel-level leak (driver bug), node reboot. Fix: implementer addresses the missed cleanup step in the binding's hard-close path. |
| **Severity** | **P2** (per-node RDMA capacity loss; observable; gate-2 audit blocks release on detected leak) |

### F-NG11: Replay attack with captured pre-rotation cert

| Field | Value |
|---|---|
| **Description** | An attacker captures a `(cert, request payload, idempotency_key)` triple from a client and attempts to replay it after the client's cert has rotated. |
| **Blast radius** | None if mTLS + CRL/OCSP enforcement is correct (A-NG19). |
| **Detection** | The pre-rotation cert is on the CRL; the server rejects the mTLS handshake before the gRPC layer is reached. |
| **Degradation** | Per A-NG19, the threat model relies on mTLS handshake validation against the CRL/OCSP source (ADR-023). The dedup window (A-NG10) is irrelevant to replay safety; it is a retry-correctness mechanism. An attacker with a long-validity uncovered cert and a captured ciphertext could in principle replay during the cert's NotBefore-NotAfter window — bounded by the per-cert validity policy, which ADR-042 inherits unchanged. |
| **Recovery** | None needed if CRL is current. If CRL update lags revocation, mitigation is to shorten cert validity windows (operational tuning, not ADR-042 scope). |
| **Severity** | **P0 if mTLS handshake validation is bypassed** (would be a critical bug); **N/A** in the spec'd design assuming ADR-023 holds. |

---

## FUSE wrapper failures (libfuse-swap, ADR-043 §D2)

These failure modes were promoted from `specs/implementation/libfuse-swap.md` per round-3 finding F3-H2 in `2026-05-09-adv-gate1-libfuse-swap-findings.md`. They govern the `kiseki-fuse` safe wrapper around libfuse 3.x. Each failure mode is exercised by a test in Acceptance criterion 8 of the libfuse-swap plan.

### F-FUSE-1: Reply token dropped without consume

| Field | Value |
|---|---|
| **Description** | A Rust handler returns or panics without consuming its libfuse reply token. The token's `Drop` impl runs while libfuse still holds the request slot. |
| **Blast radius** | Single FUSE request; userspace caller sees `EIO` and the request slot is freed. No daemon-wide state corruption. |
| **Detection** | `Drop` impl issues `fuse_reply_err(req, EIO)`, increments `kiseki_fuse_drop_without_consume_total{op}`, logs at WARN. Debug builds additionally panic. Operator runbook alerts on non-zero counter. |
| **Degradation** | Userspace caller sees `EIO` on the affected op; subsequent ops on the same handle continue normally. Logic bug in the handler is preserved as a counter signal rather than a hung session. |
| **Recovery** | None needed at the FUSE layer. Handler bug must be fixed in source; counter alert routes to engineering. |
| **Severity** | **P3** (single op affected; no propagation) |

### F-FUSE-2: Async handler cancellation mid-call

| Field | Value |
|---|---|
| **Description** | A tokio task driving a FUSE handler is cancelled (its future is dropped) before the handler completes. |
| **Blast radius** | Single FUSE request. Plaintext buffers held by the cancelled future are released; without `ZeroOnCancel` discipline (I-FUSE-4) those buffers might sit in freed allocator slabs holding plaintext. |
| **Detection** | Wrapper observes the bridge's `Sender` was dropped without `send()`; logs at WARN with request ID. Userspace sees `EINTR` (POSIX-correct cancellation signal). |
| **Degradation** | Affected op returns `EINTR`; userspace caller retries or aborts per its own logic. `ZeroOnCancel<Vec<u8>>` zeroes plaintext on drop, so cached plaintext doesn't leak into other allocations. |
| **Recovery** | None needed. Cancellation is a normal POSIX signal path. Frequency tracked by `kiseki_fuse_handler_cancellations_total`; high cancellation rate suggests upstream backpressure or runaway timeouts. |
| **Severity** | **P3** (single op affected; F-CC3 cached-plaintext exposure window inherited from existing `Zeroizing` discipline) |

### F-FUSE-3: libfuse session thread crash

| Field | Value |
|---|---|
| **Description** | The dedicated `kiseki-fuse-session` thread exits unexpectedly: panic in libfuse, `EIO` from kernel `/dev/fuse` (rare; suggests kernel-side disconnect), or external signal. |
| **Blast radius** | The FUSE mount becomes dead (no handler can be dispatched). Userspace processes against the mount hang on every syscall until OOM-killed or the mountpoint is `fusermount3 -uz`'d. The kiseki-client process is otherwise alive (S3, native, remote-http surfaces unaffected) until F-FUSE-3's response triggers. |
| **Detection** | The wrapper observes the session thread's `JoinHandle` resolves; logs at ERROR with the panic payload or exit cause. |
| **Degradation** | **Default**: kiseki-client process aborts (fail-fast, preserves the pre-swap shape where a fuser session crash effectively crashes the daemon). **Operator opt-in (`KisekiFuseConfig::auto_remount = true`)**: attempts one re-mount with the same options; if the re-mount also crashes, falls back to abort. |
| **Recovery** | Process abort triggers the operator's existing daemon-restart machinery (systemd, supervisord, container orchestrator). Auto-remount mode is OFF by default because it can mask serious bugs. |
| **Severity** | **P3** (single client; mount restart is the recovery path; affects only that mount's userspace processes) |

---

## Access control failures (inside a tenant, `theorem.md` clause (Z))

F-Acc1 is built (ADR-059 step 4), the others are specified and not built.

### F-Acc1: The tenant's identity provider cannot be reached

| Field | Value |
|---|---|
| **Description** | The provider is down, or its signing keys cannot be fetched. |
| **Blast radius** | Logins of that tenant. Tokens and derived keys that were given out go on working until they expire. |
| **Detection** | Fetching the signing keys fails; the age of the last good set is a metric per tenant (`kiseki_identity_provider_keys_age_seconds`, on the node that leads the control plane), where the cluster fetches them. It starts again at 0 when another node leads; `kiseki_identity_provider_fetch_failures_total` counts what fails. |
| **Degradation** | A token is checked against the last good set of signing keys. One signed with a key that is not in it is not taken: it is refused, or answered with "unavailable" as long as the provider has not said that there is no such key. Nobody is let in without an identity because of it. |
| **Recovery** | By itself when the provider answers again. |
| **Severity** | **P2** (new sessions of one tenant) |

### F-Acc2: A provider's signing key is stolen

| Field | Value |
|---|---|
| **Description** | Somebody else can make tokens for any identity of the tenant. |
| **Blast radius** | All data of that tenant that any identity may read or change. No other tenant: a provider speaks for its own tenant only (I-Acc1). |
| **Detection** | Not by Kiseki. The audit log shows what each identity did. |
| **Degradation** | None: such a token is valid. |
| **Recovery** | The tenant changes the signing key at the provider, and the tenant's admin removes the old one from Kiseki, which also ends the keys derived from tokens that it signed. |
| **Severity** | **P1** (one tenant's data) |

### F-Acc3: A node judges by old rights

| Field | Value |
|---|---|
| **Description** | A node is cut off from the shard that holds a directory's list, or from the control plane that holds the namespace's list and policy. |
| **Blast radius** | Requests that this node serves. |
| **Detection** | The node knows how old its copy is (I-Acc9). |
| **Degradation** | A copy that is too old is not used: the request is answered with "unavailable", neither served nor refused. An answer that says "no" would be a statement about rights that the node cannot make. |
| **Recovery** | By itself when the node catches up; clients go to another node meanwhile. |
| **Severity** | **P2** (one node) |

### F-Acc4: A tenant locks itself out

| Field | Value |
|---|---|
| **Description** | A rights list or a policy leaves nobody the right to change it. |
| **Blast radius** | The object, the directory and what is below it, or the namespace. |
| **Detection** | Requests are refused. |
| **Degradation** | None. |
| **Recovery** | The tenant's admin may change rights in the whole tenant (I-Acc10), whatever the lists and the policy say, and the change is recorded. The cluster's admin cannot help. |
| **Severity** | **P3** (own doing, can be undone) |

---

## Failure severity summary

| Severity | Count | Examples |
|---|---|---|
| P0 | 2 | System key manager loss, system master key compromise (F-NG11 replay attack: P0 *if mTLS bypass exists*; design-resistant, see A-NG19) |
| P1 | 10 | Tenant KMS loss, log corruption, all members of a shard lost (F-C4, not possible yet), key compromise, algo deprecation, control plane down, control plane quorum loss (F-O8), network partition (wide), crypto-shred with cached plaintext (F-CC3) |
| P2 | 14 | Shard quorum loss, compaction storm, stale view, federation peer down, chunk loss, crypto-shred window, network partition (narrow), advisory outage, advisory audit storm, no keys for a sealed read (F-NG5), native heartbeat starvation if observed (F-NG7), **RDMA QP-cleanup leak under churn (F-NG15)** |
| P3 | 28 | Gateway crash, client crash, device failure, split latency, replay attack (S3 layer), bitmap corruption, extent leak, cache crash plaintext (F-CC1), L2 NVMe corruption (F-CC2), staging NVMe exhaustion (F-CC4), drain interrupted (F-O4), drain refused (F-O5), merge/split race (F-O6), node-add mid-operation (F-O7), merge convergence timeout (F-O9), node joins while another is dead (F-O10, not built), native cert/payload mismatch (F-NG1), native stream interrupted (F-NG2), native leader-change mid-stream (F-NG3), native lease holder crash (F-NG4), native heartbeat starvation steady-state (F-NG7), native cert revocation mid-stream (F-NG8), native clock skew (F-NG9), native proxy mid-fail (F-NG10), native multi-chunk PUT partial failure (F-NG12), **native binding-probe failure (F-NG14)** |

P2-if-regressed: F-NG13 (TrustedCompute multi-chunk latency cliff — captured for future audit; the design rules it out: the keys are in the answer).

Total: **55 failure modes**, six of them (F-Acc1 to F-Acc4, F-C4 and F-O10) of parts that are not built, catalogued with blast radius, detection,
degradation, and recovery.
