Feature: Chunk Storage - Encrypted chunk persistence, placement, and lifecycle
  The Chunk Storage context stores and retrieves opaque encrypted chunks,
  manages placement across affinity pools, handles replication/EC, runs
  GC based on refcounts, and enforces retention holds.

  Background:
    Given a Kiseki cluster with 3 affinity pools:
      | pool       | device_class | durability | devices |
      | fast-nvme  | NVMe-U.2     | EC 4+2     | 24      |
      | bulk-nvme  | NVMe-QLC     | EC 8+3     | 48      |
      | meta-nvme  | NVMe-U.2     | replicate-3 | 12      |
    And tenant "org-pharma" exists with cross-tenant dedup opted in (global-hash chunk IDs)
    And tenant "org-defense" exists with the default per-tenant dedup (HMAC chunk IDs)

  # --- Happy path: chunk write ---

  # @unit Scenario "Write a chunk with HMAC ID" moved to crate-level unit test:
  # kiseki-crypto/src/chunk_id.rs::hmac_chunk_id_unique_per_tenant_no_cross_dedup

  # --- Placement and affinity ---

  # Not built: nothing moves data from a pool that is nearly full to another
  # one. A full pool refuses the write ("Chunk pool full returns a clean 507",
  # multi-node-raft.feature).
  @library @deferred-feature
  Scenario: Pool capacity exhausted triggers rebalance
    Given pool "fast-nvme" is at 95% capacity
    When a new chunk targets "fast-nvme"
    Then the chunk is placed in "fast-nvme" if space exists after cleanup
    And the control plane is notified to trigger data migration to "bulk-nvme" if needed
    And the chunk write is not silently redirected without policy approval

  # --- GC and refcounting ---

  # --- Repair and failure ---

  # Device failure: "A dead disk is given up when its chunks are stored
  # again", below, on running servers; the piece that is computed again from
  # parity: crates/kiseki-chunk-cluster/src/scrub_adapters.rs.

  # Not built: nobody is told of a lost chunk but who reads it or asks for its
  # repair. That the read fails is in "6-node EC read fails when 3 fragments
  # are unrecoverable", below.
  @library @deferred-feature
  Scenario: Chunk unrecoverable - insufficient EC parity
    Given chunk "c99" has EC 4+2 encoding
    And 3 of 6 fragments are lost (exceeds parity tolerance of 2)
    When repair is attempted
    Then repair fails
    And a ChunkLost event is emitted
    And the Composition context is notified that compositions referencing "c99" have data loss
    And the cluster admin is alerted

  # UNPARKED (ADR-057 §1 claim 2, 2026-12-13). The audit claim was parked
  # because the step wrote the audit event itself and then asserted the
  # log was non-empty, so it passed whether or not any production path
  # emitted. Emission now exists at the enforcement point, so the claim
  # is restored as @integration rather than restored in place: the old
  # @library step did a local EC encode/decode round-trip and never
  # called RepairChunk, so adding the audit line back to it would have
  # re-created the fabrication, not fixed it.
  #
  # These two drive the real `StorageAdminService.RepairChunk` over the
  # data port and read the serving node's own audit log over HTTP
  # (`local_only=true`, so a peer's unrelated event cannot satisfy the
  # assertion). Multi-node because the scrub scheduler is `None` without
  # fabric peers and RepairChunk then refuses before reaching emission.
  # Not built: a repair asks each node whether it has its piece, not whether
  # the bytes of it are still right.
  @library @deferred-feature
  Scenario: Admin-triggered chunk repair verifies integrity
    Given the cluster admin suspects corruption on device "nvme-22"
    When the admin triggers RepairChunk for all chunks on "nvme-22"
    Then each chunk's EC/replication integrity is verified
    And any corrupted fragments are rebuilt from parity

  @integration @multi-node @cross-node
  Scenario: Admin-triggered chunk repair is recorded in the audit log
    Given a 3-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    And the cluster admin triggers RepairChunk on node-1 for the written chunk
    Then node-1 records that repair in its audit log as accepted

  # The sharper half of ADR-057 §2: emission sits inside the same
  # `Result` arm as the outcome, so a refused repair cannot be recorded
  # as a successful one. A shared helper taking the outcome as an
  # argument — which §2 rejects — is what would eventually get this
  # wrong, and this scenario is what would catch it.
  @integration @multi-node
  Scenario: A refused chunk repair is recorded as refused, not accepted
    Given a 3-node kiseki cluster
    When the cluster admin triggers RepairChunk on node-1 for an unknown chunk
    Then node-1 records that repair in its audit log as refused, not accepted

  # I-A1 falsifier: the shipped audit log is append-only with strictly
  # increasing sequences. Two refused repairs give two admin-action events
  # on node-1; both must remain, in strictly increasing sequence order.
  @integration @multi-node @lemma:I-A1
  Scenario: The audit log keeps every event in strictly increasing sequence order (I-A1)
    Given a 3-node kiseki cluster
    When the cluster admin triggers RepairChunk on node-1 for an unknown chunk
    And the cluster admin triggers RepairChunk on node-1 for an unknown chunk
    Then node-1's audit log holds both refused repairs in strictly increasing sequence order

  # D29a 2d-4 (D39b): the audit log is one replicated log, not one per
  # node. Each node records a refused repair, so at least two of the three
  # records are forwarded by a follower to the audit leader. Every node's
  # replica must then hold all three, at the same sequence on every node,
  # each carrying the origin of the node that recorded it. A per-node log,
  # a follower that never forwards, or a record stamped with any origin
  # other than its recorder's fails here. The harness is plaintext, so
  # the origin is the follower's declared address as the leader bound it
  # (D39a); the certificate path is covered by unit tests only.
  @integration @multi-node @cross-node @lemma:I-A1
  Scenario: Every node's audit record reaches every replica with its origin (I-A1)
    Given a 3-node kiseki cluster
    When the cluster admin triggers RepairChunk for an unknown chunk on every node
    Then every node's audit log holds all three refused repairs at the same sequences
    And each of those repairs carries the origin of the node that recorded it

  # --- Encryption invariant enforcement ---

  # I-K10 falsifier: by default a chunk id is keyed by the tenant's dedup
  # key; the unkeyed content hash is only for tenants that opt in to
  # cross-tenant dedup, which no shipped path offers.
  @integration @multi-node @cross-node @lemma:I-K10
  Scenario: A chunk id is keyed, never the plain hash of its content (I-K10)
    Given a 3-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    Then every chunk id of the written object is keyed, not the hash of its plaintext

  # --- Edge cases ---

  @library
  Scenario: Chunk write during pool rebalance
    Given pool "fast-nvme" is rebalancing (migrating chunks to "bulk-nvme")
    When a new chunk targets "fast-nvme"
    Then the chunk is written to "fast-nvme" if capacity allows
    And the rebalance continues independently
    And the new chunk is not automatically included in the migration

  # --- Workflow Advisory integration (ADR-020) ---
  # Chunk Storage acts on affinity / prefetch / dedup-intent / retention-intent
  # hints and emits locality-class and pool-backpressure telemetry to the
  # caller. Hints are preferences; placement remains server-authoritative
  # (I-WA9). Ownership is checked before any telemetry is computed (I-WA6).

  # @unit scenarios moved to crate-level unit tests:
  # "Affinity hint preference" → kiseki-chunk/src/store.rs::placement_works_without_affinity_hints
  # "Dedup-intent { per-rank }" → kiseki-chunk/src/store.rs::dedup_intent_per_rank_skips_dedup
  # "Dedup-intent { shared-ensemble }" → kiseki-chunk/src/store.rs::dedup_intent_shared_ensemble_uses_normal_dedup
  # "Locality-class telemetry" → kiseki-chunk/src/store.rs::locality_class_telemetry_shape
  # "Pool backpressure k-anonymity" → kiseki-chunk/src/store.rs::pool_backpressure_k_anonymity_sentinel

  # Not built: nothing sends the warning (TELEMETRY_CHANNEL_REPAIR_DEGRADED).
  @library @deferred-feature
  Scenario: Repair-degraded read emits telemetry without leaking topology
    Given a chunk in the caller's composition is being read while EC repair is in progress
    When the read succeeds from the remaining shards
    Then a repair-degraded warning telemetry event is emitted to the caller's workflow
    And the event contains only { composition_id, degraded: true, severity: advisory } - no device, node, or parity-shard identifiers (I-WA11)

  # --- Cross-node placement and fabric fallback (Phase 16a) ---
  #
  # Replication-N is the only durability strategy in 16a; EC fragment
  # distribution lands in 16b. Each peer holds the whole envelope at
  # `fragment_index = 0`. Spec: phase-16-cross-node-chunks.md (rev 4),
  # ADR-005, ADR-026.
  #
  # Visibility contract (ADR-047 §F-3 / I-CS2 / I-V2, #226/#227): the
  # composition row is volatile-at-ack on async surfaces — no node serves
  # it to a client before the log has it (the inspection used below shows
  # it on the ingress node at once), and visibility is BOUNDED-STALE (hydration ≤ ~100 ms poll +
  # drain). The chunk-id discovery sweep below therefore polls with a
  # bounded 2 s budget (`composition_chunks_any_node`); the fragment-
  # PLACEMENT assertions stay strict.

  @integration @multi-node @cross-node
  Scenario: Replication-3 places one fragment on each node
    Given a 3-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    Then every chunk of the composition has a fragment on node-1
    And every chunk of the composition has a fragment on node-2
    And every chunk of the composition has a fragment on node-3
    And the cluster placement for every chunk lists all 3 nodes

  # Promoted to @integration via the test-only drop-fragment knob
  # (DELETE /admin/test/chunk/{id}/fragment/{idx}; gated by
  # KISEKI_ENABLE_TEST_KNOBS=1). Drops node-2's local fragment
  # AFTER the PUT lands (so dedup isn't an issue), then reads
  # via node-2 — local miss must fall back to fabric. Chunk-id
  # discovery uses the same bounded-stale sweep as above (ADR-047
  # async-ack visibility).
  @integration @multi-node @cross-node
  Scenario: Read falls back to fabric when local fragment is missing
    Given a 3-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    And node-2's local fragment for the chunk is dropped
    Then S3 GET from node-2 returns the same 1MB
    And node-2 issued at least 1 fabric GetFragment calls for the read

  @integration @multi-node @cross-node
  Scenario: GC marks chunks tombstoned on every node when refcount drops to 0 (I-C2)
    Given a 3-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    And the composition is deleted via S3 DELETE on node-1
    Then within 30 seconds every chunk's refcount on the leader drops to 0
    And every chunk is tombstoned in the cluster state on every node
    # Local fragment deletion is on the orphan-fragment scrub
    # cadence (10 min per shard) — too slow for BDD. The tombstone
    # invariant is what guarantees the scrub will eventually clean
    # up; the periodic e2e perf cluster catches any stuck-fragment
    # regressions in real time.

  # I-C2 falsifier: the scenario above would pass if every decrement
  # tombstoned. Here a second key still references the chunk, so no
  # node may tombstone it.
  # GH #343: failed until the state machine counted a Create's references
  # (a dedup hit left the shared chunk at refcount 1, so one delete
  # tombstoned it). The failing test for Phase 24 step 6.
  @integration @multi-node @cross-node @lemma:I-C2
  Scenario: A chunk still referenced by another key is not tombstoned (I-C2)
    Given a 3-node kiseki cluster
    When a client writes the same 1MB under two keys
    Then both keys share one chunk with refcount 2 on the leader
    When the first key is deleted via S3 DELETE
    Then within 30 seconds the shared chunk's refcount on the leader drops to 1 and no node tombstones it

  # Where a chunk must stay, the wait is longer than a node takes to free one: the grace period of
  # 2 s here, and 10 s until the shards have decided on every older write (ADR-030).
  #
  # A chunk's id is the same in all of a tenant's buckets, but each bucket's
  # shard counts its own references. The default bucket is on the bootstrap
  # shard, the other on a shard of its own.
  @integration @multi-node @cross-node @lemma:I-C2
  Scenario: Deleting an object leaves the default bucket's object with the same content whole (I-C2)
    Given a 3-node kiseki cluster whose chunk GC runs every second
    When a client writes the same 1MB to a new bucket and to the default bucket through node-1
    And the object in the new bucket is deleted through node-1
    Then after 40 seconds every node still holds the other object's chunk
    And the other object is read back from every node

  @integration @multi-node @cross-node @lemma:I-C2
  Scenario: Deleting the default bucket's object leaves the same content in another bucket whole (I-C2)
    Given a 3-node kiseki cluster whose chunk GC runs every second
    When a client writes the same 1MB to a new bucket and to the default bucket through node-1
    And the object in the default bucket is deleted through node-1
    Then after 40 seconds every node still holds the other object's chunk
    And the other object is read back from every node
    # Nothing uses the content any more: every node gives up its copy.
    When the other object is deleted through node-2
    Then within 60 seconds no node holds its chunk

  # GH #263. The bytes of the small object are with its log entry, and no
  # reference is counted for it. Its delete lowered the row all the same.
  @integration @multi-node @cross-node @lemma:I-C2
  Scenario: Deleting a small object leaves the chunk with the same content (I-C2)
    Given a 3-node kiseki cluster whose chunk GC runs every second
    When a client writes the same 100 bytes to the default bucket and as an upload to a new bucket
    And the object in the default bucket is deleted through node-1
    Then after 40 seconds every node still holds the other object's chunk
    And the other object is read back from every node
    When the other object is deleted through node-2
    Then within 60 seconds no node holds its chunk

  # I-SF6 as amended by G60. The log counts no reference to a small object's
  # bytes, so each node looks for itself which of them no object has.
  @integration @multi-node @cross-node
  Scenario: The bytes of a small object leave when no object has them (I-SF6)
    Given a 3-node kiseki cluster whose chunk GC runs every second
    When a client writes two small objects with the same content and a third with its own
    And one of the two is deleted and so is the third
    Then within 60 seconds no node has the third object's bytes
    And every node still has the bytes that the other of the two needs
    And the other object is read back from every node
    When the other object is deleted through node-2
    Then within 60 seconds no node has the bytes that the two shared

  # ADR-040 D12. A PUT over an object ends it as a delete does: its references are given up
  # once, so what another object has too stays until that one is replaced as well.
  # Mutants: I-C2-replaced-rows-stay, I-C2-a-replaced-row-says-nothing.
  @integration @multi-node @cross-node @lemma:I-C2
  Scenario: The bytes of an object leave when another one has replaced it (I-C2)
    Given a 3-node kiseki cluster whose chunk GC runs every second
    When a client writes the same 1MB to two keys and 100 bytes to a third
    And other content replaces the first and the third through node-2
    Then within 60 seconds no node has the third object's bytes
    And after 40 seconds every node still holds the other object's chunk
    When other content replaces the second through node-1
    Then within 60 seconds no node holds its chunk
    And the other object is read back from every node

  # F-D7, ADR-030 (amendment of 2026-12-30). No row ever named such a chunk, so no delete does
  # either. Here an orphan is one after 8 seconds, not after a day.
  @integration @multi-node @cross-node
  Scenario: A chunk that no object ever had leaves, and the part of an upload that goes on does not (F-D7)
    Given a 3-node kiseki cluster whose chunk GC runs every second
    When a client stores a part of each of two uploads and gives up the first
    Then within 90 seconds no node has the part of the upload that was given up
    And 20 seconds later the nodes that had the other part still have it
    And the other upload completes and is read back from every node

  # I-C2b, ADR-051 rev 2 Alternative C (D28e): while any retention hold
  # is in force no node reclaims chunk data, on any path. The hold is
  # placed through ControlService on a follower, which forwards it to the
  # control-plane leader (ADR-025's SubmitControlCommand), and is
  # acknowledged only once every node has it. The last step is the
  # falsifier's control: once the hold is released the same delete does
  # reclaim, so the chunk surviving above is the hold's doing.
  # Escalation 2026-12-15-retention-hold-does-not-reach-chunk-deletion.
  @integration @multi-node @cross-node @lemma:I-C2b
  Scenario: No node reclaims a deleted chunk while a retention hold is in force (I-C2b)
    Given a 3-node kiseki cluster whose chunk GC runs every second
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    And the composition's chunks are recorded
    And retention hold "litigation-1" is placed on namespace "default" through a control-plane follower
    And the composition is deleted via S3 DELETE on node-1
    Then after 40 seconds every node still holds the chunk
    When retention hold "litigation-1" is released through the control-plane leader
    Then within 60 seconds node-1 no longer holds the chunk

  # I-C2b, ADR-010 §2 (G74): a HIPAA tag makes a hold of its own. What the tenant deletes in such a
  # bucket stays for six years: no client has it any more, it goes on counting for the quota, and
  # nobody can have it removed early. The bucket without the tag is the control: there all is gone.
  # Mutants: I-C2b-a-tag-keeps-nothing, I-C2b-the-admin-removes-what-is-kept.
  @integration @multi-node @cross-node @lemma:I-C2b
  Scenario: What is deleted where HIPAA applies stays, and nobody can remove it early (I-C2b)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a tenant with two buckets, one of them tagged HIPAA
    And it stores an object in each, which takes as much space as it is long
    When it deletes all that it stored, each object through another node
    Then no node has any of them for a client
    And its admin sees those of the bucket with the tag at every node, and they count for its quota
    And its admin cannot remove them, and can give one a name again, which every node serves

  # ADR-010 T5: a clock that is wrong ends nothing early, and does not say either that something
  # was over long ago. The nodes look at each other's clocks every ten seconds.
  # Mutants: I-C2b-the-sweep-has-a-clock-of-its-own, I-C2b-the-gateway-has-a-clock-of-its-own.
  @integration @multi-node @cross-node @lemma:I-C2b
  Scenario: Six years are counted by the clocks of the nodes together (I-C2b)
    Given a 3-node mTLS kiseki cluster that looks each second for what can leave
    And a tenant with two buckets, one of them tagged HIPAA
    And it stores an object in each, which takes as much space as it is long
    When it deletes all that it stored, each object through another node
    Then nothing that is kept leaves while one node after the other says it is seven years later
    And an object is over since the time that two of three clocks say
    And all that is kept leaves once every clock says that it is seven years later

  # I-V4, ADR-060: a client makes a read pin, and what is deleted after it stays readable by
  # it on every node while the chunk GC runs. It goes when the pin does.
  # Mutants: I-V4.patch, I-V4-the-server-keeps-no-pins.
  @integration @multi-node @cross-node @lemma:I-V4
  Scenario: A read pin shows a namespace as it was, on every node (I-V4)
    Given a 3-node kiseki cluster whose chunk GC runs every second
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    And the composition's chunks are recorded
    And a client makes a read pin of the bucket at node-1
    And the composition is deleted via S3 DELETE on node-1
    Then after 40 seconds every node still holds the chunk
    And every node serves the object by the pin, and none without it
    When the client releases the pin at node-2
    Then within 15 seconds no node answers by the pin
    And within 60 seconds node-1 no longer holds the chunk

  # --- Multi-node integration (requires multi-server harness) ---

  @integration
  Scenario: S3 PUT on single-node server stores data locally
    Given a running kiseki-server
    When a client writes 1MB via S3 PUT
    Then S3 GET returns the same 1MB
    And the server did not report quorum errors

  @integration @multi-node
  Scenario: S3 PUT on 3-node cluster replicates to all nodes
    Given a 3-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    Then S3 GET from node-2 returns the same 1MB
    And S3 GET from node-3 returns the same 1MB

  @integration @multi-node
  Scenario: Writes resume on new leader after leader kill
    Given a 3-node kiseki cluster
    When the current leader is killed
    Then a new leader is elected within 15 seconds
    When a client writes 1MB via S3 PUT to the cluster
    Then S3 GET from any surviving node returns the same 1MB
    And the killed node is restarted and rejoins the cluster

  # I-C8 (4), I-D1. The chunk records and the Raft state are on another disk
  # than the chunks. The node knows which device it had, so it does not take the
  # new, empty one for it: the chunks are missing, not broken, and it stores
  # them again itself. The 10-minute scrub of the other nodes is too late here.
  @integration @multi-node
  Scenario: A node that lost its chunk device starts, and stores its chunks again
    Given a 3-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    And node-3 is restarted without its chunk device
    Then S3 GET from node-3 returns the same 1MB
    And node-3 has every chunk of the object again within 60 seconds

  # I-D5, I-D2, ADR-050. The other copies of the chunks are not asked: what the
  # node moves it reads from the device itself.
  @integration @multi-node
  Scenario: A disk is emptied and taken out of a node that works on
    Given a 3-node kiseki cluster whose nodes have two data devices each
    And a client has written 40 objects of 1 MB
    Then node-2 does not let the fuller one of its data devices be taken out
    When that device is evacuated while the client writes 20 more, and node-2 is killed and started meanwhile
    Then node-2 gives the device up within 90 seconds, and lets it be taken out
    When the device is gone, and node-2 is started again
    Then node-2 has as many chunks as node-1, and gives back every object
    And the audit log has each step of the device

  # I-D1, I-D5. Nothing can be read from a dead disk. The node gives it up when
  # it has all that was on it from the others.
  @integration @multi-node
  Scenario: A dead disk is given up when its chunks are stored again
    Given a 3-node kiseki cluster whose nodes have two data devices each
    And a client has written 40 objects of 1 MB
    When the fuller one of node-3's data devices dies, and is evacuated
    Then node-3 gives the device up within 90 seconds, and lets it be taken out
    And node-3 has as many chunks as node-1, and gives back every object
    And the audit log says that the device is not there

  # I-L5, clause (D). Five nodes keep three whole copies of a chunk, six keep
  # EC 4+2. What was stored before must be found where and how it was stored.
  @integration @multi-node @ec @lemma:I-L5
  Scenario: A cluster that has grown from 5 to 6 nodes still finds its objects
    Given a 5-node kiseki cluster that will grow
    When a client writes 1MB via S3 PUT to node-1
    And a sixth node is added, and every node is restarted with the longer list
    Then S3 GET from node-1 returns the same 1MB
    And S3 GET from node-5 returns the same 1MB
    When a client writes 1MB via S3 PUT to node-1
    Then S3 GET from node-5 returns the same 1MB

  # Regression witness for the GCP 2026-05-02 perf-cluster failure: a
  # 6-node cluster takes the EC 4+2 code path (defaults_for(>=6)),
  # which 3-node tests don't exercise. The GCP run surfaced ~83%
  # PutFragment unavailable + 1760 quorum-lost events + zero log lines.
  # This scenario must succeed on the same configuration before we
  # claim cross-node fabric is production-ready at scale.
  #
  # @flaky: the 6-node harness occasionally hits node-1 /health timeout
  # when the BDD process is concurrently spinning up 3-node + 6-node +
  # 20-node singletons (each with their own port allotments). Passes
  # in isolation. Cucumber retries up to 2× per acceptance.rs config.
  @integration @multi-node @ec @flaky
  Scenario: 6-node cluster — PUT lands EC 4+2 fragments without quorum loss
    Given a 6-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    Then the leader's fabric_quorum_lost_total stays at zero
    And S3 GET from node-2 returns the same 1MB

  # Scale-out witness. The 6-node case is degenerate for EC: every
  # chunk's placement is the full {1..6} set, so the rendezvous-hash
  # placement selector is never exercised. 20 nodes pick 6 of 20 per
  # chunk — the placement-routing path that hides bugs the 6-node
  # test can't surface.
  @integration @multi-node @ec @slow
  Scenario: 20-node cluster — PUT routes via rendezvous-hash placement
    Given a 20-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    Then the leader's fabric_quorum_lost_total stays at zero
    And S3 GET from node-2 returns the same 1MB

  # Promotion of the @library "Read falls back to fabric" scenario —
  # in EC 4+2 mode every reader naturally fans out (only owns 1 of 6
  # fragments locally), so the fabric-fetch path is the steady-state
  # read path. Asserting on the per-peer GET metric is the
  # observable replacement for the @library "first tries local, miss"
  # narrative which can't be expressed without a fault-injection knob.
  @integration @multi-node @ec
  Scenario: 6-node EC read fans out fragments via fabric
    Given a 6-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    Then S3 GET from node-2 returns the same 1MB
    And node-2 issued at least 4 fabric GetFragment calls for the read

  # Promotion of the @library "Write requires 2-of-3 quorum (D-5)"
  # scenario, reframed for EC 4+2. Killing 3 of 6 nodes cannot isolate
  # the chunk quorum: 3 of 6 is not a voter majority, so the intent
  # quorum (I-CS1) could not be reached either, and the scenario would not
  # show which of the two refused. Denying the chunk fabric on three non-leaders
  # instead leaves the writer 1 local + 2 remote fragment acks, short of
  # the 4 EC 4+2 needs, while all six voters still ack the intent.
  @integration @multi-node @ec @lemma:I-L5
  Scenario: 6-node EC write fails when 3 of 5 followers cannot ack fragments (D-5)
    Given a 6-node kiseki cluster
    And three non-leader nodes have their incoming fabric denied
    Then a 1MB S3 PUT to the leader fails with quorum lost
    And the leader's fabric_quorum_lost_total ticked at least 1
    And the refused object appears on no node within 5 seconds
    And all nodes' incoming fabric is allowed

  # Promotion of the @library "Chunk unrecoverable - insufficient EC
  # parity" scenario. EC 4+2 tolerates loss of 2 fragments; 3 lost is
  # past the parity floor and must surface as ChunkLost on the
  # client. Writes BEFORE the kill so the fragments exist; the kill
  # destroys 3 of the 5 fragments held by remote peers (plus the
  # leader's own = 1 local fragment surviving). Read needs ≥4
  # fragments → fails.
  #
  # node-1 lists the bucket before the kill. Killing 3 of 6 nodes
  # also takes the metadata Raft groups below quorum, and an object read
  # first needs its node's store confirmed within the staleness bound
  # (I-CS2): without a recent confirmation the honest answer is 503
  # (unavailable), which pre-empts the EC path this scenario tests. The
  # bucket listing (names only, so no chunk is read or cached; a HEAD
  # reads the body) confirms node-1's store,
  # so the GET after the kill, inside the bound, reaches the chunk layer
  # and fails on fragments.
  @integration @multi-node @ec
  Scenario: 6-node EC read fails when 3 fragments are unrecoverable
    Given a 6-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    Then an S3 listing of the bucket on node-1 finds the object
    When 3 follower nodes are killed
    Then a S3 GET from node-1 fails with chunk lost
    And the killed nodes are restarted and rejoin the cluster

  # Witness for the GCP 2026-05-02 "1 of 6 readers fails AEAD" bug
  # (the crypto fields were in a side table that the leader's
  # local-fragment write bypassed, so peers fetching the leader's
  # fragment received zeros; they are in the fragment's record now). A single PUT/GET pair has only ~33% chance of
  # reproducing it (the bug fires when rendezvous-hash placement
  # puts the leader at index 0 or 1) and reading from a single
  # follower roulettes inside that. N=10 PUT/GET cycles reading
  # from every alive node deterministically (~98%) catches the same
  # asymmetry: any chunk where the leader sits at placement[0..1]
  # surfaces a 5xx on at least one follower's read. Bumping N would
  # close the residual flake further at the cost of test time.
  @integration @multi-node @ec
  Scenario: 6-node EC PUT/GET round-trips preserve crypto on every node
    Given a 6-node kiseki cluster
    When the client performs 10 1MB PUT/GET-from-every-node cycles via node-1
    Then every cycle returned the original bytes from every node
