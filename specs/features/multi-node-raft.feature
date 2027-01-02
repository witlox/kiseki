Feature: Multi-node Raft — replication, failover, and consistency (ADR-026)

  Raft-per-shard with 3 replicas. Metadata (deltas) replicated via Raft.
  Chunk data uses EC directly. Leader election on failure.

  Background:
    Given a Kiseki cluster with 3 storage nodes [node-1, node-2, node-3]
    And shard "s1" has Raft group on [node-1 (leader), node-2, node-3]

  # === Replication ===

  @library @slow
  Scenario: Delta replicated to majority before ack (I-L2)
    When a client writes a delta to shard "s1" via node-1 (leader)
    Then the delta is written to node-1's local log
    And replicated to at least one follower (node-2 or node-3)
    And the client receives ack only after majority commit

  @library @slow
  Scenario: Read after write — consistent on leader
    When a client writes delta with payload "test" to shard "s1"
    And immediately reads from shard "s1" on node-1 (leader)
    Then the delta with payload "test" is returned

  # How old a read on a follower may be: "An object read on a lagging follower
  # is not answered older than its staleness bound (I-CS2)" and "A POSIX read
  # on a lagging follower waits for an acknowledged write (I-V3)", below.
    # Note: reads go through leader by default. Follower reads are opt-in.

  # === Leader election ===

  @library @slow
  Scenario: Leader failure triggers election (F-C1)
    When node-1 (leader of shard "s1") becomes unreachable
    Then an election begins among node-2 and node-3
    And a new leader is elected within 300-600ms
    And writes to shard "s1" resume on the new leader

  @library @slow
  Scenario: Election does not lose committed deltas
    Given 100 deltas committed to shard "s1"
    When the leader fails and a new leader is elected
    Then all 100 committed deltas are present on the new leader
    And the sequence numbers are continuous (I-L1)

  @library @slow
  Scenario: Concurrent elections across shards — bounded storm
    Given node-1 hosts leader for 30 shards
    When node-1 fails
    Then 30 elections start with randomized timeouts (150-300ms jitter)
    And all elections complete within 2 seconds
    And no two elections on the same shard overlap

  # === Quorum ===

  @library @slow
  Scenario: Quorum loss blocks writes (F-C2)
    Given shard "s1" has 3 members [node-1, node-2, node-3]
    When node-2 and node-3 both become unreachable
    Then writes to shard "s1" fail with QuorumLost error
    And reads from node-1 (old leader) may still succeed (stale)

  @library @slow
  Scenario: Quorum restored — writes resume
    Given shard "s1" has lost quorum (only node-1 reachable)
    When node-2 comes back online
    Then quorum is restored (2 of 3)
    And writes to shard "s1" resume
    And node-2 catches up via log replay

  # === Member management ===

  @library @slow
  Scenario: Add replica to shard
    Given shard "s1" has 3 members
    When a new node-4 is added as a member
    Then node-4 receives a snapshot of the current state
    And begins receiving new log entries
    And shard "s1" now has 4 members

  @library @slow
  Scenario: Remove replica from shard
    Given shard "s1" has 4 members
    When node-4 is removed from the group
    Then node-4 stops receiving log entries
    And shard "s1" returns to 3 members
    And quorum requirement adjusts accordingly

  # === Network transport ===

  # TLS between the nodes: "The Raft port speaks only mTLS with storage-node
  # certificates (I-Auth1)" (authentication.feature).

  @library @slow
  Scenario: Network partition — minority side cannot elect
    Given nodes [node-1, node-2] are partitioned from [node-3]
    Then [node-1, node-2] form majority and elect a leader
    And [node-3] cannot form quorum alone
    And [node-3] accepts no writes

  # === Snapshot and recovery ===

  @library @slow
  Scenario: New member catches up via snapshot
    Given shard "s1" has 100,000 committed entries
    When a new node-4 joins the group
    Then node-4 receives a snapshot (not 100k individual entries)
    And the snapshot contains the full state machine state
    And node-4 begins receiving new entries from the snapshot point

  @library @slow
  Scenario: Crashed node recovers from local log + network
    Given node-2 crashes with 50,000 entries committed
    When node-2 restarts
    Then it loads its local redb log (entries it already had)
    And receives missing entries from the leader
    And catches up without needing a full snapshot

  # === Placement ===

  @library @slow
  Scenario: Shard members placed on distinct nodes
    When a shard is created with replication factor 3
    Then the 3 Raft members are placed on 3 different nodes
    And no two members share the same physical node

  @library @slow
  Scenario: Rack-aware placement (if configured)
    Given rack-awareness is enabled
    When a shard is created with replication factor 3
    Then the 3 members are placed in at least 2 different racks

  # === Shard migration via membership change (ADR-030) ===

  @library @slow
  Scenario: Shard migrated to SSD node via learner promotion
    Given shard "s1" has voters on [node-1, node-2, node-3] (all HDD)
    And node-4 is an SSD node with available capacity
    When the control plane initiates migration of "s1" to node-4
    Then node-4 is added as a learner
    And node-4 receives a snapshot and catches up
    And node-4 is promoted to voter
    And one HDD node is removed from the voter set
    And writes continue throughout without interruption

  @library @slow
  Scenario: Learner added as read accelerator (ADR-030 §7)
    Given shard "s1" has voters on [node-1, node-2, node-3]
    When an SSD learner is added on node-4
    Then node-4 receives the Raft log but does not vote
    And node-4 can serve read requests
    And removing node-4 does not affect write quorum

  # === Node lifecycle / drain (I-N1..I-N7 — ADR-035, spec-only) ===

  @library @slow
  Scenario: Operator drains a node — leadership transfers off
    Given the cluster has 4 Active nodes [node-1, node-2, node-3, node-4]
    And node-1 leads shards "s1" and "s2"
    And node-1 holds voter slots in shards "s1", "s2", "s3"
    When the cluster admin issues `DrainNode(node-1)`
    Then node-1's state transitions Active → Draining
    And leadership for "s1" is transferred to a voter on another node (node-2 or node-3 per I-L12)
    And leadership for "s2" is similarly transferred
    And node-1 holds zero leader assignments

  @library @slow
  Scenario: Drain completes with full re-replication (I-N3, I-N5)
    Given node-1 is Draining and has been stripped of leadership
    And node-1 still holds voter slots in shards "s1", "s2", "s3"
    When the drain orchestrator runs voter replacement for each affected shard
    Then for each shard, a learner is added on a surviving node and caught up to the leader's committed index
    And the learner is promoted to voter
    And node-1 is removed from the voter set
    And RF=3 is preserved at every intermediate state — no shard observes RF<3 during the drain
    And once all three shards have completed voter replacement, node-1 transitions Draining → Evicted

  @library @slow
  Scenario: Drain refused at RF floor (I-N4)
    Given the cluster has exactly 3 Active nodes [node-1, node-2, node-3]
    And every shard has voters on all 3 nodes (RF=3)
    When the cluster admin issues `DrainNode(node-1)` without first adding a replacement
    Then the request is rejected with "DrainRefused: insufficient capacity to maintain RF=3"
    And node-1 remains in state Active
    And no leadership transfer or voter replacement is attempted
    And the refusal is recorded in the cluster audit shard (I-N6)

  @library @slow
  Scenario: Drain proceeds after replacement node is added (I-N4 mitigation)
    Given the cluster has 3 Active nodes and a previous DrainRefused for node-1
    When the cluster admin adds node-4 (now 4 Active nodes)
    And the cluster admin re-issues `DrainNode(node-1)`
    Then the drain is accepted
    And voter replacements target node-4 first by best-effort placement
    And the drain completes per the standard protocol

  @library @slow
  Scenario: Drain cancellation returns node to Active (I-N7)
    Given node-1 is in state Draining
    And voter replacement has completed for "s1" but not yet for "s2" or "s3"
    When the cluster admin issues `CancelDrain(node-1)`
    Then node-1 transitions Draining → Active (the only permitted reverse transition)
    And pending voter replacements for "s2" and "s3" are aborted
    And the completed voter replacement for "s1" is NOT rolled back
    And the cluster operates correctly with the resulting placement
    And the cancellation is recorded in the cluster audit shard

  @library @slow
  Scenario: Evicted state is terminal (I-N1)
    Given node-1 is in state Evicted
    When the cluster admin attempts to re-activate node-1
    Then the request is rejected with "node identity is Evicted; re-add requires fresh node identity"
    And node-1 remains in state Evicted

  @library @slow
  Scenario: Degraded node is eligible as drain replacement target (ADV-035-10)
    Given the cluster has 4 nodes: node-1 (Active), node-2 (Active), node-3 (Degraded), node-4 (Active)
    And node-4 holds voter slots in shards "s1", "s2", "s3"
    When the cluster admin drains node-4 with node-3 as the replacement
    Then node-3 (Degraded) is eligible as a replacement voter target
    And voter replacements may be placed on node-3
    And the drain completes successfully

  @library @slow
  Scenario: Failed node recovers after eviction — stale membership harmless (ADV-035-5)
    Given node-1 was Failed and then drained to Evicted
    When node-1 physically recovers and its Raft instances restart
    Then node-1 receives AppendEntries with a higher term showing its removal
    And node-1 steps down and does not rejoin any voter set
    And the control plane NodeRecord for node-1 remains Evicted

  # === Performance ===

  @library @slow
  Scenario: Write latency within SLO
    When 1000 sequential delta writes are performed
    Then the p99 write latency is under 500µs (TCP) or 100µs (RDMA)

  @library @slow
  Scenario: Throughput scales with shard count
    Given 10 shards on 3 nodes
    When all 10 shards receive concurrent writes
    Then total throughput is approximately 10x single-shard throughput
    And per-shard throughput is not degraded by other shards

  # === Cross-node chunk replication (Phase 16a) ===
  #
  # These scenarios verify the ClusterChunkService fabric layer that
  # makes a 3-node cluster genuinely tolerant of single-node loss.
  # See specs/implementation/phase-16-cross-node-chunks.md (rev 4)
  # and ADR-026 for the design rationale (D-1, D-5, D-6, D-7, D-10).
  #
  # These scenarios are NO LONGER `@smoke` (changed 2026-12-12). They
  # each spawn 3+ `kiseki-server` children through the cluster-harness
  # singletons, and on a 4-vCPU GitHub runner that hits the port / fd
  # contention deadlock documented at
  # `crates/kiseki-acceptance/tests/acceptance.rs:723` — observed as a
  # 62-minute hang with no output on run 48964037179, the first CI run
  # in which the BDD job had ever executed (it had been skipped behind a
  # failing Clippy job in every prior run).
  #
  # They are not lost coverage: `bdd.yml` ("Slow Tier") runs the FULL
  # BDD suite on every push to `main`, so these run ~10 minutes after
  # merge instead of before it. The accepted window is one merge. The
  # fast lane (`KISEKI_BDD_FAST=1`) now carries only in-process
  # `@library` / `@unit @smoke` scenarios, which need no child
  # processes and cannot deadlock on runner resources.
  #
  # Re-tagging any of these `@smoke` requires first fixing the harness
  # contention — raising the concurrency cap is not sufficient, since
  # the cap of 4 was tuned on a dev laptop, not a 4-vCPU runner.

  @integration @multi-node @cross-node
  Scenario: Cross-node read after leader-only PUT (closes B-3)
    Given a 3-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    Then S3 GET from node-2 returns the same 1MB
    And the GET on node-2 was served from its local store, not via fabric

  # I-T6, F-NG9. Mutant: I-T6-the-clocks-are-not-compared.
  @integration @multi-node
  Scenario: Every node notices a clock that is off, and the one it belongs to knows it (I-T6)
    Given a 3-node kiseki cluster
    Then within 30 seconds every node shows the clocks of the others within 0.5 seconds
    When node-2's clock runs 20 seconds ahead
    Then within 30 seconds node-1 and node-3 show node-2's clock 20 seconds off
    And only node-2 says that its own clock is off
    When node-2's clock is right again
    Then within 30 seconds every node shows the clocks of the others within 0.5 seconds
    And no node says that its own clock is off

  # ADR-040 Phase 18 closure. The 3rd GCP perf run (2026-05-04) hit
  # this gap directly: `PUT /<fresh-bucket>` registered the
  # namespace ONLY on the contacted node, follower hydrators saw
  # the Create delta for an unregistered namespace and skipped in
  # transient retry forever (`reason="namespace_not_registered"`).
  # The scenario above uses the bootstrap "default" bucket where
  # every node pre-registers the namespace at boot, so the symptom
  # never surfaced in tests. This one exercises a fresh bucket
  # where only the new `OperationType::NamespaceCreate` delta makes
  # cross-node visibility work.
  @integration @multi-node @cross-node
  Scenario: Cross-node read after leader-only bucket-CREATE-and-PUT (Phase 18)
    Given a 3-node kiseki cluster
    When a client creates a fresh bucket on node-1
    And a client writes 1MB to that fresh bucket on node-1
    And every follower has received the fragment
    Then S3 GET from any follower in the fresh bucket returns the same 1MB

  # GH #102: on the 6-node EC-4+2 path, the 2026-05-27 GCP run showed
  # reads failing 100% with "AEAD authentication failed" after EC
  # decode. The 3-node cross-node read scenarios above only exercise
  # Replication-3 (whole-envelope, no EC reassembly). This drives the
  # real EC-4+2 cross-node read: PUT on node-1, GET on node-2 (which
  # holds only one fragment, so it must collect + decode + decrypt
  # across the fabric).
  @integration @multi-node @cross-node
  Scenario: 6-node EC-4+2 cross-node read round-trips via S3 (GH #102)
    Given a 6-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    Then S3 GET from node-2 returns the same 1MB

  # GH #102 / ADR-044 convergent-encryption guard (adversary Finding 3):
  # concurrent writes of IDENTICAL content collide on one content-
  # addressed chunk_id and race past the dedup-skip onto the EC fan-out.
  # Pre-fix (random nonce) the fragments tore → AEAD fail on read; the
  # deterministic nonce makes every seal byte-identical so reads stay
  # consistent. S3-only, so not blocked by the native-proxy harness gap
  # (#103).
  @integration @multi-node @cross-node @dedup
  Scenario: 6-node EC-4+2 concurrent identical-content writes dedup and read back (GH #102)
    Given a 6-node kiseki cluster
    When 4 clients concurrently PUT identical 1MB content to distinct keys
    Then S3 GET of each key from node-2 returns the identical 1MB

  # D28g stage 1 (ADR-026 "Raft group configuration"): a log shard group has
  # 3 voters on distinct nodes. Every other node is a learner: it holds the
  # log, so it can read, hydrate and forward, and a drain can promote it
  # (I-N3). The bootstrap shard keeps every node as a voter.
  @integration @multi-node @cross-node
  Scenario: A namespace's shards have 3 voters and every other node as a learner (ADR-026)
    Given a 6-node kiseki cluster
    And a 6-shard namespace "placed" with leaders distributed across the cluster
    Then every shard of the namespace has 3 voters and the other nodes as learners

  # GH #111: distributed multi-shard writes. A `--shards N` namespace
  # spreads shard leaders across nodes; an S3 PUT landing on a node that
  # does NOT lead the target shard must forward the built append to the
  # leader's LogService (the gateway append-forwarder), not 500 with
  # "leader unavailable". All objects are written to node-1 on purpose,
  # so ~5/6 route to remote-led shards and exercise the forward.
  @integration @multi-node @cross-node @forwarding
  Scenario: Distributed multi-shard S3 writes forward to the shard leader (GH #111)
    Given a 6-node kiseki cluster
    And a 6-shard namespace "msfwd" with leaders distributed across the cluster
    When 60 distinct 64KB objects are written via S3 to node-1
    Then every S3 write committed with no errors
    And each object reads back identically from node-2

  # GH #115: when the chunk-store device fills, the gateway must return a
  # clean 507 Insufficient Storage (POSIX ENOSPC shape), not the opaque
  # `device full -> quorum lost 0/N -> 500` chain the perf matrix hit.
  # The cluster's chunk device is capped to 16 MiB so a handful of 1 MiB
  # PUTs fills it. This is the real failure-mode fix end-to-end on a
  # spawned binary — previously only unit + @library-mock coverage.
  @integration @multi-node @capacity @enospc
  Scenario: Chunk pool full returns a clean 507, not a 500 (GH #115)
    Given a single-node cluster with a capped chunk device
    When distinct 1MB S3 objects are PUT until the chunk device is full
    Then at least one PUT returns HTTP 507 Insufficient Storage
    And no PUT returns HTTP 500

  # GH #115: capacity + dedup observability — the per-node storage gauges
  # (used/total/logical/physical) were registered but never set; this
  # asserts they're live end-to-end (gauge -> aggregator -> capacity API)
  # on a real Replication-3 cluster. Identical content must dedup so the
  # cluster-wide logical bytes exceed the physical bytes.
  @integration @multi-node @capacity @dedup
  Scenario: Capacity and dedup are observable on a real cluster (GH #115)
    Given a 3-node kiseki cluster
    When 20 distinct and 20 identical 256KB S3 objects are written for capacity accounting
    Then the cluster capacity report shows non-zero used bytes
    And the cluster dedup ratio exceeds 1.0

  @integration @multi-node @cross-node
  Scenario: Read survives leader failure (D-1)
    Given a 3-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    And the current leader is killed
    Then a new leader is elected within 15 seconds
    And S3 GET from any surviving node returns the same 1MB within 5 seconds
    And the killed node is restarted and rejoins the cluster

  # Promoted to @integration via the test-only fabric-deny knob
  # (POST /admin/test/fabric/deny-incoming/1; gated by
  # KISEKI_ENABLE_TEST_KNOBS=1). Denying a node's PutFragment handler
  # makes it return Unavailable WITHOUT touching Raft — so the cluster
  # still has Raft quorum (3 alive, 3 voters) but fabric acks fall short.
  #
  # Deny the TWO NON-LEADER nodes (discovered at run time), not a fixed
  # node-2 + node-3: Raft election is non-deterministic, and if the leader
  # is itself node-2 or node-3 then denying node-2 + node-3 still leaves
  # the leader's own ack + node-1's ack = 2 = a real 2-of-3 quorum, so the
  # write correctly succeeds (the old fixed-pair phrasing flaked on exactly
  # this). Isolating the actual leader leaves it with only its own ack
  # (1 < min_acks=2) → genuine quorum loss, regardless of who won the
  # election. The EC 4+2 6-node D-5 in chunk-storage.feature uses the
  # same deny, on three of its five non-leaders.
  @integration @multi-node @cross-node @lemma:I-L5
  Scenario: Write requires 2-of-3 quorum (D-5)
    Given a 3-node kiseki cluster
    And the two non-leader nodes have their incoming fabric denied
    Then a 1MB S3 PUT to the leader fails with quorum lost
    And the leader's fabric_quorum_lost_total ticked at least 1
    # Nothing may refer to a chunk without a quorum.
    And the refused object appears on no node within 5 seconds
    And all nodes' incoming fabric is allowed
    # The failed attempt left its copy on the leader, which is not a quorum.
    And the same S3 PUT to the leader succeeds and at least 2 nodes hold its chunk

  # I-CS1 falsifier: the intent-path twin of D-5. The chunk fabric stays
  # open, so the chunk quorum (I-L5) is met; only the intent quorum can
  # refuse. Uses the test-only `POST /admin/test/intent/deny-incoming/{0|1}`.
  @integration @multi-node @cross-node @lemma:I-CS1
  Scenario: Write is not acknowledged without a 2-of-3 intent quorum (I-CS1)
    Given a 3-node kiseki cluster
    And the two non-leader nodes have their incoming intents denied
    Then a 1MB S3 PUT to the leader fails with intent quorum lost
    And all nodes' incoming intents are allowed

  # I-L1 falsifier: replicas agree on the committed log. Each node's
  # ReadDeltas answers from its own replica; once their tips meet, the
  # logs must be byte-identical.
  @integration @multi-node @cross-node @lemma:I-L1
  Scenario: Every replica holds the same committed log (I-L1)
    Given a 3-node kiseki cluster
    When a client writes 5 objects via the leader
    Then every node holds the same committed log for the shard

  # I-L2 falsifier: an intent leaves the intent set only into the log.
  # The leader's committer is held (test-only
  # `POST /admin/test/incorporate/pause/{0|1}`), so a write is acknowledged
  # on the intent quorum but not incorporated; the leader is then killed,
  # and the new leader must recover the write from the replicas' intents.
  @integration @multi-node @cross-node @lemma:I-L2
  Scenario: An acknowledged write survives losing the leader before incorporation (I-L2)
    Given a 3-node kiseki cluster
    And the leader's incorporation is paused
    When a client S3 PUTs an object to the leader and it is acknowledged
    Then no follower can read the acknowledged object yet
    When the current leader is killed
    Then a new leader is elected within 15 seconds
    And within 30 seconds the acknowledged object is readable from the new leader
    And the killed node is restarted and rejoins the cluster

  # I-V3 falsifier: a POSIX read on any node sees every write acknowledged
  # before it (theorem (R); ADR-013 "open() on any node"). An S3 write is
  # acknowledged before incorporation (ADR-047); a POSIX read on a node
  # whose store has not applied it waits for the shard leader's read
  # barrier and answers NFS4ERR_DELAY, never NOENT. One attempt per read:
  # a retry would absorb the lag the lemma is about.
  @integration @multi-node @cross-node @lemma:I-V3
  Scenario: A POSIX read on a lagging follower waits for an acknowledged write (I-V3)
    Given a 3-node kiseki cluster
    And one follower's hydrator is paused
    When a client S3 PUTs an object to the leader and it is acknowledged
    Then one NFSv4 LOOKUP+READ of it on the paused follower answers NFS4ERR_DELAY
    When the follower's hydrator is resumed
    Then within 15 seconds an NFSv4 LOOKUP+READ of it on the paused follower returns its body

  # I-V3, the leader half: the write is acknowledged on the intent quorum
  # but not yet incorporated, so no store anywhere holds it. The read
  # barrier waits for the leader to incorporate every intent pending when
  # the read began; a barrier that returned the tip without that drain
  # would let a follower answer NOENT.
  @integration @multi-node @cross-node @lemma:I-V3
  Scenario: A POSIX read waits for an acknowledged write the leader has not incorporated (I-V3)
    Given a 3-node kiseki cluster
    And the leader's incorporation is paused
    When a client S3 PUTs an object to the leader and it is acknowledged
    Then one NFSv4 LOOKUP+READ of it on a follower answers NFS4ERR_DELAY
    When the leader's incorporation is resumed
    Then within 15 seconds an NFSv4 LOOKUP+READ of it on a follower returns its body

  # I-V3, the intent the leader does not hold: with the leader refusing
  # incoming intents, a PUT through a follower is acknowledged on the two
  # followers alone. The read barrier must pull it into the leader by a
  # recovery round that started after the read; a barrier that only
  # drained the leader's own intents would let the other follower answer
  # NOENT. The leader's periodic pull (I-L2) would fetch it too, so it is
  # switched off here: this scenario is about the barrier.
  @integration @multi-node @cross-node @lemma:I-V3
  Scenario: A POSIX read sees a write acknowledged without the leader (I-V3)
    Given a 3-node kiseki cluster whose leader does not pull missed intents
    And the leader has its incoming intents denied
    When a client S3 PUTs an object to a follower and it is acknowledged
    Then one NFSv4 LOOKUP+READ of it on the other follower answers NFS4ERR_DELAY or its body
    And within 15 seconds an NFSv4 LOOKUP+READ of it on the other follower returns its body
    And all nodes' incoming intents are allowed

  # I-V3 through the kernel, ADR-013 "open() on any node": two client
  # machines, mounted on two nodes. What one stored when its program closed
  # the file, the other one's next open reads, although its kernel has the
  # pages, the size and the names of before.
  # Mutant: verification/mutants/I-V3-open-keeps-old-pages.patch.
  @integration @multi-node @cross-node @lemma:I-V3
  Scenario: A file stored on one mount is read on a mount of another node (I-V3)
    Given a 3-node kiseki cluster
    And a client mount on the leader and another one on a follower
    Then each of 20 contents of one file, stored in turn on the two mounts, is what the other one reads next

  # I-CS2 falsifier: an object read is answered only from a store confirmed,
  # within the namespace's staleness bound (default 5 s, D27b), to cover the
  # shard's log. Once a write has been in the log for longer than the bound,
  # a follower whose hydrator is held behind it cannot be confirmed and must
  # answer 503. A 404 would be an absence no prefix within the bound
  # supports (theorem clause (R)).
  @integration @multi-node @cross-node @lemma:I-CS2
  Scenario: An object read on a lagging follower is not answered older than its staleness bound (I-CS2)
    Given a 3-node kiseki cluster
    And one follower's hydrator is paused
    When a client S3 PUTs an object to the leader and it is acknowledged
    And the write has been in the log longer than the object-read staleness bound
    Then an S3 GET of it on the paused follower answers 503
    And an S3 HEAD of it on the paused follower answers 503
    When the follower's hydrator is resumed
    Then within 15 seconds an S3 GET of it on the paused follower returns its body

  # I-K14, ADR-044: the tenant's admin has its data compressed. What is
  # written from then on takes less room, on every node, and is read back as
  # it was; what was there stays as it is. How well data compresses can be
  # seen in its stored length, so nothing is compressed where HIPAA applies:
  # not in a bucket with that tag, and a tenant that has it cannot turn it on.
  # Mutants: verification/mutants/I-K14.patch (the proven function says yes to
  # HIPAA) and I-K14-tag-not-asked.patch (the bucket's tag is not looked at).
  @integration @multi-node @cross-node
  Scenario: A tenant has its data compressed, except where HIPAA applies (I-K14)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a tenant with two buckets, one of them tagged HIPAA
    And it stores an object in each, which takes as much space as it is long
    When its admin turns compression on with kiseki-admin
    Then a new object takes less than a tenth of that in the bucket without the tag, whichever node stores it
    And still as much in the bucket with the tag
    And every node gives back all that was stored, before and after
    And the tenant's audit trail says that it was turned on
    And the admin of a tenant that is tagged HIPAA itself cannot turn it on

  # I-CC9, ADR-031 §12 K4, K5: each node tells a client what it may keep of what it reads: by what
  # both admins set, and nothing where HIPAA applies.
  # Mutants: verification/mutants/I-CC9-tag-not-asked.patch (the bucket's tag is not looked at)
  # and I-CC9-off-is-not-heard.patch (the cluster's switch does not count for a tenant).
  @integration @multi-node @cross-node
  Scenario: A client is told what it may keep, by what both admins set and by the tags (I-CC9)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a tenant with two buckets, one of them tagged HIPAA
    And it stores an object in each, which takes as much space as it is long
    Then every node lets a client keep what it reads in the bucket without the tag, and nothing of the other
    When the tenant's admin allows a cache of 5 GiB with kiseki-admin, and the cluster's one of 7 GiB
    Then every node tells the client 5 GiB
    And once a cluster admin turns caches off, every node tells it to keep nothing, until that is taken back
    And the tenant's audit trail says what its admin set

  # ADR-031 §12: a mount with a directory for it keeps what it reads on this machine's disk, where
  # nobody can read it, for as long as the server says that it may, and shows no old version of it.
  # Mutants: verification/mutants/I-CC1-plain-on-the-disk.patch (a part is not sealed),
  # I-CC9-kept-against-a-no.patch (what the server says does not count) and
  # I-V3-the-version-stays.patch (an open does not say which version is read from now on).
  @integration @multi-node @cross-node @lemma:I-CC12
  Scenario: What a mount reads is kept on its machine's disk, sealed, until it changes or the key goes (I-CC1, I-CC9, I-CC12)
    Given a 3-node mTLS kiseki cluster that holds tenant keys for 5 seconds
    And a tenant with two buckets, one of them tagged HIPAA
    And a mount of each with a cache directory, and another one of the bucket without the tag
    When a program stores a file of 3 MiB in each bucket and reads it
    Then the one without the tag is on the disk of its mount, where nobody can read it, and nothing of the other
    And its mount shows it once more while no node answers
    When the file is written anew on the other mount
    Then its mount shows the new content at the next open
    When the tenant's keys are destroyed
    Then its mount refuses the file, and nothing is left on the disk

  # ADR-031 §12 K10: before a job a dataset is fetched into a pool, and the job's mount takes the
  # pool. What was staged counts for as long as it is the current version, and goes with the key.
  # Mutant: verification/mutants/I-CC11.patch (staging_within_bounds is turned around).
  @integration @multi-node @cross-node @lemma:I-CC12
  Scenario: A dataset is fetched before a job, and the mount of the job reads it from the disk (I-CC9, I-CC11, I-CC12)
    Given a 3-node mTLS kiseki cluster in which nothing may be staged
    And a tenant with two buckets, one of them tagged HIPAA
    And a dataset of two files in the bucket without the tag, and a directory for the caches
    Then kiseki-client refuses to stage it, and leaves nothing on the disk
    When the cluster's admin allows staging, and kiseki-client stages it in the background
    Then both files are on the disk, where nobody can read them
    When the mount of a job is given what was staged
    Then the program that staged it ends
    And the mount shows both files while no node answers, though it has read neither before
    And a file that was written anew since is shown as it is now
    When the tenant's keys are destroyed
    Then the mount refuses the files, and nothing of what was staged is left

  # I-L10, ADR-033 §1a: a tenant's admin makes a bucket that begins with several shards, within the
  # bounds that a cluster admin sets, and gets no right to its data by that.
  # Mutants: verification/mutants/I-L10.patch (resolve_tenant_requested_shards is turned around)
  # and I-L10-leaders-in-one-place.patch (the first node leads all of them).
  @integration @multi-node @cross-node
  Scenario: A tenant's admin makes a bucket with several shards, within the bounds that it is given (I-L10)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a tenant whose admin gets no bucket with four shards, since nobody set bounds for it
    When a cluster admin allows the tenant two to six shards for a bucket
    Then its admin gets no bucket with seven shards or with one, and one with four
    And every node has the four shards of it, and more than one node leads them
    And a client of the tenant writes objects into it once its admin lets it, and reads them from every node
    And the tenant's audit trail has the bounds, and who made the bucket with how many shards

  # I-T2, ADR-025: a tenant stores no more than the cluster's admin lets it,
  # and no more than its own admin does, whichever nodes its clients go to.
  # What one node lets in the others count a moment later, the parts of an
  # upload too, which are in no log. Mutants:
  # verification/mutants/I-T2.patch (the proven function lets everything in)
  # and I-T2-parts-not-told.patch (a node tells the others of no parts).
  @integration @multi-node @cross-node
  Scenario: No node lets a tenant store more than its quota (I-T2)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a tenant with a bucket
    When a cluster admin sets a ceiling for the tenant with kiseki-admin
    And the tenant's own admin, who cannot set more than that, sets less
    Then half of what is left fits, and more than the rest is refused by every node
    And what one node has of an upload counts at the others
    And what is deleted makes room again, at another node too
    And the tenant's admin sees how much is used, who was refused and who set the limits

  # GH #716, ADR-040 §D11: an upload is in the memory of the node that began it.
  # Its id names that node, and every other node asks it, for S3 and for the
  # native API. What the nodes ask each other, only a node may ask. Mutants:
  # verification/mutants/upload-only-where-it-began.patch (no node asks another)
  # and upload-asked-by-a-tenant.patch (a tenant may ask as a node does). Who of
  # a tenant may go on with an upload: crates/kiseki-gateway/tests/uploads.rs.
  @integration @multi-node @cross-node @lemma:I-L5 @lemma:I-T1
  Scenario: An upload in parts goes through every node, whichever node has it (I-L5, I-T1)
    Given a 3-node mTLS kiseki cluster
    And a tenant with a bucket
    When a client begins an upload at node-1 and sends its parts through all nodes at once
    Then another tenant that knows the upload's id finds no such upload at any node
    And node-3 completes the upload, and every node reads all of it
    And the same goes for a client of the native API
    And an upload that is ended through another node is gone at every node
    When node-1 is killed while it has an upload
    Then the other nodes answer for that upload that it is not available now
    And when node-1 is back without it, no node has such an upload

  # I-T2, ADR-025 Q4: the operations of a second. Three nodes are asked at once
  # for far more than the tenant may have, and together let in about that much.
  # Mutants: verification/mutants/I-T2-rates-let-in.patch (nobody is refused)
  # and I-T2-ops-not-told.patch (a node tells the others of no operations, so
  # each lets in the whole limit).
  @integration @multi-node @cross-node
  Scenario: All nodes together let a tenant ask for no more a second than its quota (I-T2)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a tenant with a bucket
    And an object that every node reads
    When a cluster admin limits the tenant's data operations a second
    Then what all nodes together let in is near the limit, and the rest is told to slow down
    And operations on metadata go on, and without the limit so do all others

  # I-K9 falsifier: a compliance tag bounds how old a read may be, and no
  # preference loosens it. Two buckets prefer 10 s; one is tagged HIPAA
  # (2 s). Both have a write in the log for longer than 2 s that a held
  # follower does not have. The untagged one may still answer "no such
  # object", and does: that shows the tag makes the difference. Mutant:
  # verification/mutants/I-K9.patch (the tag is not asked for).
  @integration @multi-node @cross-node @lemma:I-K9
  Scenario: A HIPAA tag bounds the age of a read whatever the namespace prefers (I-K9)
    Given a 3-node kiseki cluster
    And two buckets that prefer reads up to 10 seconds old, one of them tagged HIPAA
    And an object of each bucket has just been read on every node
    And one follower's hydrator is paused
    When a client S3 PUTs a new object into each bucket and 2.5 seconds pass
    Then the paused follower answers 404 for the new object of the untagged bucket
    And the paused follower answers 503 for the new object of the HIPAA bucket
    When the follower's hydrator is resumed
    Then within 15 seconds the paused follower answers 200 for the new object of the HIPAA bucket

  # I-V5 falsifier: a write's answer carries a token, and a read that
  # presents it is answered from a store that holds the write, or not at all.
  # The read comes at once, inside the 5 s bound of I-CS2, so without the
  # token a lagging follower may answer 404: the second step shows that it
  # does, and so that the token is what makes the difference. Mutant:
  # verification/mutants/I-V5.patch (the token is parsed and ignored).
  # DELETE waits for the barrier with or without a token (next scenario).
  @integration @multi-node @cross-node @lemma:I-V5
  Scenario: A read that presents a write's token never misses that write (I-V5)
    Given a 3-node kiseki cluster
    And an object read has just been answered on every node
    And one follower's hydrator is paused
    When a client S3 PUTs an object to the leader and it is acknowledged
    Then an S3 GET of it on the paused follower without the token answers 404
    And an S3 GET, HEAD, LIST and DELETE on the paused follower with the token each answer 503
    When the follower's hydrator is resumed
    Then within 15 seconds an S3 GET of it on the paused follower with the token returns its body

  # A PUT is acknowledged before it is in the log; a DELETE goes straight
  # into the log. Without a barrier the DELETE lands first and the PUT then
  # brings the object back on every node: 37 of 40 in the adversary review
  # of I-V5. Mutant: verification/mutants/I-V5-delete-unfloored.patch.
  @integration @multi-node @cross-node @lemma:I-V5
  Scenario: An acknowledged DELETE is not undone by the write before it (I-V5)
    Given a 3-node kiseki cluster
    When a client S3 PUTs 40 objects through the leader and DELETEs each as soon as it is acknowledged
    Then a GET that presents the DELETE's token answers 404 for each of them
    And 2 seconds later every node still answers 404 for each of them

  # I-V2 falsifier: a read is answered from a prefix of the log. The
  # leader's committer is held, so both writes are acknowledged on the
  # intent quorum and neither is in the log. The node that took them must
  # still answer the older body and "no such object" (ADR-047 §6).
  @integration @multi-node @cross-node @lemma:I-V2
  Scenario: A read never shows a write that is not in the log yet (I-V2)
    Given a 3-node kiseki cluster
    And an object read has just been answered on every node
    And an object is stored and readable on the leader
    And the leader's incorporation is paused
    When a client overwrites it and PUTs a new object through the leader, and both are acknowledged
    Then the leader answers the first body for the one and 404 for the other
    And a LIST on the leader shows only the first
    When the leader's incorporation is resumed
    Then within 15 seconds the leader answers the acknowledged body for both

  # I-V2 falsifier, the names: a rename that changes only the store of the
  # node that took it leaves the old name on every other node, and is gone
  # after a restart. As a delta in the log it reaches each of them.
  @integration @multi-node @cross-node @lemma:I-V2
  Scenario: A rename over NFS reaches every node (I-V2)
    Given a 3-node kiseki cluster
    When a client S3 PUTs an object to the leader and it is acknowledged
    And a client renames it over NFSv4 on a follower
    Then every node's first NFSv4 answer has the object under its new name only

  # I-V2 falsifier, what has no bytes: a directory, a symlink or a file that only
  # the node that made it knows is on no other node, and is gone after a
  # restart.
  @integration @multi-node @cross-node @lemma:I-V2
  Scenario: What is made over NFS without a byte in it is on every node and outlasts a restart (I-V2)
    Given a 3-node kiseki cluster
    When a client makes a directory, a symlink and an empty file over NFSv4 on a follower
    Then every node's first NFSv4 answer has all three
    When that follower is killed and restarted
    Then every node's first NFSv4 answer has all three

  # I-V2 falsifier, the attributes: a Content-Type that is not in the log is on
  # the node that took the PUT only, and is gone after a restart.
  @integration @multi-node @cross-node @lemma:I-V2
  Scenario: An S3 object has its Content-Type on every node and keeps it over a restart (I-V2)
    Given a 3-node kiseki cluster
    When a client S3 PUTs an object with a Content-Type to a follower
    Then every node answers a GET of it with that Content-Type
    When that follower is killed and restarted
    Then every node answers a GET of it with that Content-Type

  # I-V2 falsifier, file identity: which file an object is a version of is in
  # the log. A handle that is the object's, or that only the node which gave it
  # out knows, is stale after the first write through another node, or after a
  # restart.
  @integration @multi-node @cross-node @lemma:I-V2
  Scenario: A file handle leads to its file on every node, whatever happened to it since (I-V2)
    Given a 3-node kiseki cluster
    When a client writes a file over NFSv4 on a follower and keeps its handle
    And the file is renamed, and then written to, over NFSv4 on each of the other nodes
    And that follower is killed and restarted
    Then every node's first NFSv4 answer to that handle is what was written last

  # I-V2 falsifier, several shards: they have no common order. If what happened
  # to one name is spread over them, a node that applies them in another order
  # keeps a name that was deleted, for good.
  @integration @multi-node @cross-node @lemma:I-V2
  Scenario: A deleted name is gone on every node of a namespace with several shards (I-V2)
    Given a 3-node kiseki cluster
    And a 6-shard namespace "v2names" with leaders distributed across the cluster
    And one follower's hydrator is paused
    When a client replaces and deletes 24 objects, and replaces 8 that it keeps, through the other nodes
    And the follower's hydrator is resumed
    Then every node answers 404 for each deleted one and the last body for each kept one

  # I-X3 falsifier: a replica's composition store stays reconstructible
  # from its shard's retained deltas. The watermark round prunes only to
  # the minimum hydrator position over every voter; a follower held behind
  # (test-only `POST /admin/test/hydrator/pause/{0|1}`) must find its
  # deltas still there when it resumes. Own cluster: the round runs every
  # 500 ms instead of the harness's 24 h pin.
  @integration @multi-node @cross-node @lemma:I-X3
  Scenario: Pruning never passes a lagging replica's composition store (I-X3)
    Given a 3-node kiseki cluster with a fast watermark round
    And one follower's hydrator is paused
    When a client writes 5 objects via the leader while it is paused
    And the follower's hydrator is resumed
    Then the follower serves every object written while it was paused, without a stalled hydrator

  # I-L4 falsifier: the GC boundary never passes the slowest consumer. Two
  # followers are paused at different positions; resuming the first makes
  # the second the slowest while the tip is already past it, so the
  # watermark advances to a position with live deltas above it. A boundary
  # beyond the slowest consumer prunes deltas the second still needs.
  @integration @multi-node @cross-node @lemma:I-L4
  Scenario: Pruning never passes the slowest consumer while another catches up (I-L4)
    Given a 3-node kiseki cluster with a fast watermark round
    And one follower's hydrator is paused
    When a client writes 5 objects via the leader while it is paused
    And the second follower's hydrator is paused
    And a client writes 5 more objects via the leader
    And the first follower's hydrator is resumed and the watermark advances
    And the second follower's hydrator is resumed
    Then the second follower serves every object written while it was paused, without a stalled hydrator

  # I-L4 (D4, 2026-12-22): under D27a = (a) a shard's derived views are the
  # hydrators over its replicas, and ADR-026 makes every node outside a
  # namespace shard's 3 voters a hydrating learner. The watermark round must
  # gather the learner too: a round over voters only prunes past it while it
  # is paused, and on resuming it can only install a shard base. Own
  # cluster: 4 nodes, so the shard has exactly one learner.
  # I-V1 is read directly while the learner is paused: no member's boundary
  # is past the learner's applied position.
  @integration @multi-node @cross-node @lemma:I-L4 @lemma:I-V1
  Scenario: Pruning never passes a learner's hydrator (I-L4, ADR-026)
    Given a 4-node kiseki cluster with a fast watermark round
    And a 1-shard namespace "l4-learner" with leaders distributed across the cluster
    And every shard of the namespace has 3 voters and the other nodes as learners
    And the namespace shard's learner has its hydrator paused
    When a client writes 5 objects to the namespace via its shard leader and the watermark rounds run
    Then no member has pruned the namespace shard past the paused learner's position
    And the metrics of the shard's leader name the learner as far behind
    When the learner's hydrator is resumed
    Then the learner serves every object by replay, without installing a shard base, and pruning resumes
    And the metrics of the shard's leader name nobody as far behind any more

  # I-L4's exception (owner, 2026-12-24, GH #540): a member that cannot be
  # reached for KISEKI_PRUNE_MEMBER_WAIT_S is not waited for. When it comes
  # back its own store still has the old version of the file, and the log no
  # longer has what is missing: it must refuse until it has a shard base,
  # and never answer with the old version (I-V1). Own cluster: it stops a node.
  @integration @multi-node @cross-node @lemma:I-L4 @lemma:I-V1
  Scenario: Pruning stops waiting for a node that is gone, and that node serves nothing old when it returns (I-L4, GH #540)
    Given a 4-node kiseki cluster whose pruning waits 2 seconds for an unreachable member
    And a 1-shard namespace "l4-gone" with leaders distributed across the cluster
    And every shard of the namespace has 3 voters and the other nodes as learners
    And the namespace shard's leader and learner are known
    When a client writes 5 objects to the namespace via its shard leader and the watermark rounds run
    And the namespace shard's learner stops after it has applied them
    And a client replaces all of the objects via the shard leader
    Then within 60 seconds the shard is pruned past what the stopped learner had applied
    When the stopped learner starts again
    Then it answers no object with the old content, serves the new content, and has installed a shard base

  # I-L4's last conjunct and theorem.md C5 (ADR-040 §D6.2, GH #370): the
  # boundary may advance only while the shard base is obtainable by any
  # replica, so a node that loses its composition store after the log was
  # pruned past what it held rebuilds it from a pulled shard base; replay
  # cannot, because the deltas are gone. The last step makes the scenario
  # non-vacuous: if nothing was pruned, the node would rebuild by replay
  # and install no base. Own cluster: it destroys a node's store.
  # A multipart upload is written to the completing node's store before its
  # delta is hydrated there. One goes through each node, so whichever node
  # donates the base, it has a row that it wrote itself.
  # For I-V1 this is the other half: a view that restarts at 0 enters again
  # at or above the boundary.
  # For I-L7: the names reached these stores by a local write, by hydration
  # and in the pulled base, and none of the three may leave one in clear.
  @integration @multi-node @cross-node @lemma:I-L4 @lemma:I-V1 @lemma:I-L7
  Scenario: A node that lost its composition store after pruning rebuilds it from the shard base (I-L4, ADR-040 §D6.2)
    Given a 3-node kiseki cluster of its own for shard base transfer
    When a client completes a multipart upload through each node
    And a client writes 5 objects via the leader and the watermark rounds run
    And one follower loses its composition store and restarts
    Then that follower serves every object, without a stalled hydrator
    And that follower installed a shard base
    And that follower's view is at or above the shard's GC boundary
    And no file of any node contains an object's name

  # I-SF5 (escalation 2026-12-24): a small object's bytes travel in the log
  # and are in no chunk store. A member that was away for more entries than
  # the leader keeps gets a snapshot instead, and has to have the
  # bytes all the same. Own cluster: it stops a node.
  @integration @multi-node @cross-node
  Scenario: A node that catches up by a Raft snapshot has the bytes of small objects (I-SF5)
    Given a 3-node kiseki cluster that snapshots its shards often
    When one follower stops while a client writes 400 small objects
    And the stopped follower starts again
    Then it serves every one of the small objects
    And it says that it lacks none of their bytes

  # I-SF1, I-SF2. The leader reads its own node's limits here; that another
  # member's disk counts as much are the unit tests
  # `the_log_has_what_the_disk_of_a_voter_affords` and
  # `a_member_without_a_vote_has_a_disk_too`. In every other scenario the limits
  # are at 100 %.
  @integration @multi-node @cross-node
  Scenario: Small objects are not kept in the log if the system disks are full (I-SF2)
    Given a 3-node kiseki cluster whose system disks are over their hard limit
    And the leaders say that all shards are at the floor for the reason "hard_limit"
    When a client writes an object of 4096 bytes and one of 100 bytes
    Then the bytes of the first are chunks on every node, and those of the second on none

  @integration @multi-node @cross-node
  Scenario: Small objects are kept in the log if the system disks have room (I-SF1)
    Given a 3-node kiseki cluster
    When a client writes an object of 4096 bytes and one of 100 bytes
    Then the bytes of both are chunks on no node

  # Promoted to @integration. Now reproducible: `write_chunk`
  # early-exits on `min_acks` (the slow peer's PutFragment is
  # still in flight when PUT returns success), so a follower can
  # have the Raft-committed composition delta but not yet the
  # fragment. Read on that follower must local-miss + fabric-fetch.
  # Uses the test-only `POST /admin/test/fabric/slow-ms/{ms}` knob
  # to delay node-3's incoming fabric ack; the PUT returns via
  # min_acks=2 (leader local + node-2) within ~50 ms, then the
  # GET on node-3 races ahead of the in-flight PutFragment and
  # exercises the fabric fallback.
  #
  # Switched from a "slow PutFragment" knob to "deny" — same
  # test intent (node-3 never has the local fragment so GET must
  # fan out), but race-free. Sizing history:
  #   - 1.5 s slow-down: S3 GET retry loop (30 s deadline,
  #     200 ms cadence) routinely outlasted it.
  #   - 60 s slow-down: composition-delta hydration + S3 GET
  #     retry sometimes pushed total elapsed past 60 s on slow
  #     CI runners; the slow PutFragment landed locally and the
  #     assertion saw 0 fabric GET calls.
  #   - 600 s slow-down: still raced against the leader's 10 s
  #     Endpoint timeout — once the leader timed out the slow
  #     call, retried via a different path, OR the slow handler
  #     landed somehow.
  # Deny semantics are deterministic: node-3's PutFragment
  # returns `Status::unavailable` synchronously. With min_acks=2
  # in 3-node Replication-3, leader-self + node-2 still meet
  # quorum, so the PUT returns OK. node-3 NEVER has the local
  # fragment for the rest of the test, so the GET on node-3
  # MUST fan out and the metric MUST tick. The matching
  # `incoming fabric is allowed` step at scenario end clears
  # the deny flag.
  # @flaky: GET retry races against in-flight PutFragment; the GET can
  # win the race and serve from the local fragment cache before the
  # slow PutFragment completes, missing the fabric fan-out the
  # assertion expects. The 60 s slow-down (CLAUDE.md) reduced the
  # flake rate but didn't eliminate it. Cucumber retries up to 2x.
  @integration @multi-node @cross-node @ordering @flaky
  Scenario: Composition delta arrives before fragment (D-10 cross-stream)
    Given a 3-node kiseki cluster
    And node-3's incoming fabric is denied
    When a client writes 1MB via S3 PUT to node-1
    Then S3 GET from node-3 returns the same 1MB
    And node-3 issued at least 1 fabric GetFragment calls for the read
    And node-3's incoming fabric is allowed

  @integration @multi-node @cross-node @leader-change
  Scenario: Refcount preserved across leader change (D-4)
    Given a 3-node kiseki cluster
    When a client writes 1MB via S3 PUT to node-1
    And every follower has received the fragment
    And the current leader is killed
    Then a new leader is elected within 15 seconds
    And every chunk of the composition has refcount 1 on the new leader
    And the killed node is restarted and rejoins the cluster

  # Promoted to @integration. The ClusterHarness now ships an mTLS
  # mode (`acquire_cluster_3_mtls`) that generates a CA + per-node
  # fabric certs (SAN URI `spiffe://cluster/fabric/127.0.0.{id}`) + a
  # tenant cert (SAN URI `spiffe://cluster/org/...`) via rcgen, and
  # passes the per-node paths to each spawned child via
  # `KISEKI_CA_PATH` / `KISEKI_CERT_PATH` / `KISEKI_KEY_PATH`. The
  # scenario then opens a tonic Channel signed with the TENANT cert
  # and calls `PutFragment` against node-1's data-path port — the
  # SAN-role interceptor (`fabric_san_interceptor`) rejects the call
  # with `PermissionDenied`. Closes I-Auth4 in the BDD harness.
  @integration @multi-node @cross-node
  Scenario: Tenant cert presented to fabric port is rejected (I-Auth4)
    Given a 3-node mTLS kiseki cluster
    When a tenant cert calls PutFragment against node-1's data-path port
    Then the call is rejected with PermissionDenied

  # ADR-025 (2026-12-15 amendment), D28e: under mTLS a follower forwards a
  # control-plane write to the leader's SubmitControlCommand with its fabric
  # certificate. Before 2026-12-19 the forward dialled plaintext and the
  # admin guard refused fabric certificates, so it could not succeed. Each
  # command here is accepted by a follower only once the leader confirmed
  # every voter has it.
  #
  # I-A7 (policy changes, route (a)): each hold command is recorded before
  # it takes effect, and the record reaches every replica of the audit log,
  # in the trail of the tenant that owns the namespace. The leader records
  # what the follower forwards as well, under the follower's certificate
  # (D41 step 4).
  @integration @multi-node @cross-node @lemma:I-A7
  Scenario: On an mTLS cluster a follower forwards retention holds to the control-plane leader
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    When a cluster admin places retention hold "mtls-fwd-1" on namespace "default" through a control-plane follower over mTLS
    And the cluster admin releases retention hold "mtls-fwd-1" through a control-plane follower over mTLS
    Then both forwarded hold commands were acknowledged
    And every node's audit log records retention hold "mtls-fwd-1" placed and released as policy changes in the owning tenant's trail

  # I-A7 (topology changes, route (a), owner decision R1 rev 4): a namespace
  # creation is recorded, requested and applied, in its owner's audit trail,
  # whether the cluster admin creates it or a gateway's first touch of a new
  # bucket does. That `requested` commits before the command is proposed is
  # shown by `control_audit::topology_audit_tests`, not by this scenario.
  @integration @multi-node @cross-node @lemma:I-A7
  Scenario: A namespace creation is recorded in its tenant's audit trail
    Given a 3-node kiseki cluster with cross-tenant audit reads enabled
    When the admin creates a 1-shard namespace via admin HTTP
    And a client creates a new S3 bucket on a control-plane follower
    Then every node's audit log records both namespace creations, requested and applied, in each owner's trail

  # I-A7 (cluster-admin access with the tenant's answer; policy; maintenance),
  # route (a). That an action the audit log cannot record is not taken is
  # shown by `control_service::action_audit_tests`, not by this scenario.
  @integration @multi-node @cross-node @lemma:I-A7
  Scenario: Access requests, peers and maintenance mode are recorded in the audit log
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    When a cluster admin asks for a tenant's data twice and the tenant's admin grants one and denies the other
    And the cluster admin registers a peer site and enters and leaves maintenance mode
    Then every node's audit log records the access steps in the tenant's trail and the rest in the system trail, each requested and then applied

  # I-O6, ADR-025 (2026-12-31). The setting is in the control plane, and each node goes by its own
  # copy, or takes nothing while it cannot tell.
  # Mutants: verification/mutants/I-O6-node-does-not-hear.patch (the log of a node is not told),
  # I-O6-log-is-not-asked.patch (a write does not ask it). I-O6-copy-may-be-old.patch (a node that has
  # just started does not wait until it can tell) is not found here, as the rights of an S3 request
  # wait for the same copy; the unit tests of the log's maintenance module do.
  @integration @multi-node @cross-node
  Scenario: A cluster in maintenance takes no new writes at any node (I-O6)
    Given a 3-node mTLS kiseki cluster of its own, and two buckets with objects
    When a cluster admin puts the cluster into maintenance with kiseki-admin
    Then every node refuses new objects, deletes and new buckets for now, and serves what is stored
    And no shard is split, also not for an admin
    When a node is started again meanwhile
    Then that node takes no new object at any moment
    When the cluster admin ends the maintenance
    Then every node takes writes again
    And with the shard of one bucket in maintenance, every node refuses writes to it only

  # I-A7 / I-T4: an approval permits the read, on every node, to who asked for it and to nobody
  # else. The three nodes each do one part, so an approval kept on the node that took it fails here.
  # The request named decides even though the cluster has opted in to unapproved reads, which it has
  # only so that the steps can read a tenant's trail; the refusal without a request is in the I-A3
  # scenario. Both reads that an approval opens are made: the list of the tenant's namespaces with
  # kiseki-admin, and the record of an object over HTTP.
  @integration @multi-node @cross-node @lemma:I-A7
  Scenario: A cluster admin sees a tenant's namespaces only under that tenant's approval
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And two tenants with a bucket and an object each
    When a cluster admin asks on node-1 for access to both, and on node-2 the first tenant grants one request and denies another and the second tenant grants its own
    Then node-3 lists the first tenant's namespace, and only that, under the first tenant's approval
    And node-3 refuses the same to another cluster admin, under the denied request and under the second tenant's approval
    And node-3 shows the record of the first tenant's object under that approval, and as missing under the second tenant's
    And every node's audit log holds the one permitted list and the one permitted read in the first tenant's trail
    And after a restart node-3 still accepts the approval and refuses the denied request

  # D38b S1 (review F1): with KISEKI_MGMT_ADDR on every node, the forward
  # goes to the leader's management listener (KISEKI_MGMT_PEERS). Dialling
  # the leader's data port, as before, reaches a listener that no longer
  # serves the management services.
  @integration @multi-node @cross-node
  Scenario: With management listeners a follower forwards retention holds over the management plane
    Given a 3-node mTLS kiseki cluster with management listeners
    When a cluster admin places retention hold "mgmt-fwd-1" on namespace "default" through a control-plane follower's management listener
    And the cluster admin releases retention hold "mgmt-fwd-1" through a control-plane follower's management listener
    Then both forwarded hold commands were acknowledged

  @integration @degenerate
  Scenario: 1-node cluster degenerates to local-only (D-6)
    Given a running kiseki-server
    When a client writes 1MB via S3 PUT
    Then S3 GET returns the same 1MB
    And no fabric fan-out RPCs were issued
    And the server did not report quorum errors

  # === Shard split/merge admin (ADR-033, ADR-034) ===
  # These scenarios mirror the @library split/merge in storage-admin.feature
  # and log.feature, but drive admin gRPC against a real spawned 3-node
  # cluster — exercising the multiplexed Raft transport (ADR-041) and the
  # cluster-wide consensus path of a split. Closes the @library→@integration fidelity gap that
  # the gate-2 audit flagged for shard lifecycle.
  #
  # These scenarios split the one shard of a namespace. The bootstrap shard
  # is in no namespace's map, so a split of it is refused (ADR-033 §3a).

  @integration @multi-node @shard-mgmt
  Scenario: Admin SplitShard returns a new shard id on a 3-node cluster (ADR-033)
    Given a 3-node kiseki cluster of its own for split routing
    And a fresh single-shard lifecycle namespace created via admin HTTP
    When the admin calls SplitShard for the lifecycle shard via node-1 admin gRPC
    Then the SplitShard response carries a non-empty right_shard_id distinct from the left
    And the lifecycle shard remains queryable on every node

  # The split boundary and the new shard's visibility, over the real wire
  # on a real cluster. This is the only coverage for
  # `RaftShardStore::split_shard`'s midpoint — the multi-node path — and
  # for `ListShards` enumerating a shard that `SplitShard` created. Both
  # were defects: the midpoint was computed per byte (dropping the carry,
  # so a narrow range left the source empty) and enumeration was pinned to
  # the bootstrap shard, making the new shard unreachable through the admin
  # API that had just produced it.
  @integration @multi-node @shard-mgmt
  Scenario: A split's new shard is enumerable and the boundary is the true midpoint (I-L6, I-L15 — ADR-033)
    Given a 3-node kiseki cluster of its own for split routing
    And a fresh single-shard lifecycle namespace created via admin HTTP
    When the admin calls SplitShard for the lifecycle shard via node-1 admin gRPC
    Then ListShards via node-1 admin gRPC reports both halves of the split
    And the split boundary GetShard reports is the full-width 256-bit midpoint, not the per-byte average

  # ADR-033 §3b: shards that nobody asked to be split. An hour takes 12 seconds in these
  # clusters, and a limit of a million is one of twenty; each limit is set with kiseki-admin.
  # Mutants: verification/mutants/I-L6-by-itself.patch (should_split_3d is turned around),
  # I-L11-by-itself.patch (the ratio floor is always met) and I-SF4-by-itself.patch (no wait).
  @integration @multi-node @cross-node @shard-mgmt
  Scenario: A bucket with too many objects for one shard is split by itself (I-L6, I-A7)
    Given a cluster of 3 nodes that split shards by themselves, with hours that take seconds
    And a cluster admin has turned that off with kiseki-admin
    And a bucket with too many objects for one shard, one with few, and one with too many and a directory
    Then no shard of them is split
    When the cluster admin turns it on again
    Then the first bucket has two shards on every node, and the others have one
    And a metric tells of the bucket with the directory
    And every object is read from every node
    And the audit log has the request, because of the objects, and the outcome

  @integration @multi-node @cross-node @shard-mgmt
  Scenario: A bucket gets shards for the nodes by itself once it has objects enough (I-L11)
    Given a cluster of 3 nodes that split shards by themselves, with hours that take seconds
    And a bucket with a few objects, and one with a single object
    Then the first bucket gets five shards for three nodes, one split at a time, and the other keeps one
    And every object is read from every node
    And the audit log has the request, because of the nodes, and the outcome

  @integration @multi-node @cross-node @shard-mgmt
  Scenario: A shard that one name keeps busy is not split again and again (I-SF4, I-L6)
    Given a cluster of 3 nodes that split shards by themselves, with hours that take seconds
    When one name of a bucket is written all the time, more than one shard is to take
    Then its shard is split, the half that has the name is left alone for the first wait, and is then split again
    And every object is read from every node
    And the audit log has the request, because of the writes, and the outcome

  # ADR-034 §4a: shards that nobody asked to be merged. A day takes 288 seconds here, and an hour 12.
  # Mutants: verification/mutants/I-L13-by-itself.patch (can_merge_adjacent_shards is turned
  # around) and I-L13-quarter.patch (combined_under_quarter_ceiling is).
  @integration @multi-node @cross-node @shard-mgmt
  Scenario: Shards that are quiet for long are merged by themselves, as far as the nodes can spare them (I-L13, I-L11)
    Given a cluster of 3 nodes that split shards by themselves, with hours that take seconds
    And three buckets with 9 shards and few objects, of which the tenant's admin keeps the shards of the second, and the third has a directory
    Then no shard of them is merged, as a day is not over
    When the cluster admin sets that an hour is enough
    Then the first bucket keeps the five shards that three nodes need, and the others have nine
    And no merged shard is left open, and a metric tells of the bucket with the directory
    And every object is read from every node
    And the audit log has the request of each merge and its outcome

  # ADR-034 §2b. A merged shard has no keys any more, but its log is still needed: by a node that
  # has not read it to its end, by a read pin, by who gives up a reference that it counts. The leader
  # of the control plane asks all nodes, and one that is away may need it. The shard that took the
  # keys is merged and closed in turn, and one that was split from a closed shard goes on.
  # Mutants: I-L14-silent-node-lets-go.patch (no answer is a yes) and
  # I-L14-files-of-a-closed-shard-stay.patch.
  @integration @multi-node @cross-node @shard-mgmt
  Scenario: A merged shard leaves every node once none needs its log (I-L14)
    Given a cluster of 3 nodes that split shards by themselves, with hours that take seconds
    And a bucket with 7 shards and objects in each of them
    When node-3 is stopped and the cluster admin merges the first shard into the second
    Then the running nodes keep the first shard open
    When node-3 is started again
    Then no node has the first shard or a file of it
    And every object is read from every node
    When the cluster admin splits the second shard and merges its lower half into the upper one
    Then no node has the second shard or a file of it
    When each node is restarted in turn
    Then no node has the first shard or a file of it
    And no node has the second shard or a file of it
    And objects are replaced and deleted on every node
    And every object is read from every node
    And the audit log says that both shards were closed

  # I-N4 (ADR-035 §3): a 3-node cluster cannot drain a node without first
  # adding one, since the other two cannot hold RF=3 voters.
  @integration @multi-node @shard-mgmt
  Scenario: A drain that would leave fewer than RF voters is refused (I-N4)
    Given a 3-node kiseki cluster
    When the operator requests a drain of node-3
    Then the drain is refused for insufficient capacity to maintain RF=3
    And node-1's admin HTTP API lists no drain in progress
    And the audit log records node-3's refused drain (I-N6)

  # D28k (I-N4 over chunk width): a drain must move every chunk fragment on
  # the node to a node that is not draining. Under EC 4+2 a 6-node cluster
  # places every chunk on all six nodes, so the other five cannot take the
  # drained node's fragments, and the drain is refused at submission.
  @integration @multi-node @shard-mgmt
  Scenario: A drain that would leave fewer nodes than a chunk's fragments is refused (I-N4, D28k)
    Given a 6-node kiseki cluster
    When the operator requests a drain of node-3
    Then the drain is refused for insufficient capacity to maintain RF=6
    And node-1's admin HTTP API lists no drain in progress

  # GH #342 (ADR-035 §3, I-N2/I-N3): the drain is replicated through the
  # control plane. Each shard leader promotes a caught-up learner and only
  # then removes the drained node, so no shard drops below 3 voters, and
  # the node ends with no slot at all. Data written before the drain still
  # reads back. D28k (I-N5): the drained node's chunk fragments are copied
  # to the node each chunk left free before it is evicted. Seven nodes,
  # since EC 4+2 on six leaves no free node and I-N4 refuses that drain.
  # A shard that is split meanwhile gets its leader among the nodes that stay (ADV-033-8).
  @integration @multi-node @cross-node @lemma:I-N3
  Scenario: A drained node's voter slots move to caught-up learners (I-N3, GH #342)
    Given a 7-node kiseki cluster of its own for draining
    And a 14-shard namespace "drn" with leaders distributed across the cluster
    And every shard of the namespace has 3 voters and the other nodes as learners
    When 30 distinct 128KB objects are written via S3 to node-1
    And somebody looks at the voters of the namespace's shards all the time
    And the operator drains node-2
    Then node-2 tells the clients of its native API that it drains, on every binding (I-NG28)
    When a shard that node-2 still votes in is split
    Then node-2 votes in the new shard and is not given it to lead (I-N2, I-L12)
    And the shards that lose node-2 as a voter took their turns, one at a time (I-SF4)
    And node-2 holds no slot in any shard of the namespace, which keep 3 voters each, seen from node-1
    And each object reads back identically from node-3
    And node-1's admin HTTP API reports node-2 Evicted
    And node-2's server process exits on its own
    And node-2's intent stores were sealed before its removal
    And every chunk of the objects has all 6 fragments on nodes other than node-2
    And the audit log records node-2 going Active to Draining to Evicted (I-N6)

  # The deployment profile is per cluster (owner decision, 2026-12-19). The
  # control plane records the profile once; a node whose KISEKI_PROFILE
  # differs stops rather than run a profile other than its cluster's. The
  # harness clusters without TLS run the dev profile. The node restarts with
  # test: under production it would stop before joining, on the loopback
  # peer list (D38b S3b) or on mlock (D26c-i), and the scenario would no
  # longer witness the profile rule.
  @integration @multi-node
  Scenario: A node whose deployment profile differs from its cluster's stops
    Given a 3-node kiseki cluster
    When node-3 is restarted with KISEKI_PROFILE=test
    Then node-3's server process exits with a failure
    And node-3's output names the cluster profile rule
    And node-3 restarted with the cluster's profile rejoins the cluster

  # ADR-030, "votes leave slow disks" (owner decision, 2026-12-30): where the nodes have different disks,
  # a majority of each shard's voters and its leader come to be on fast ones. Nobody asks for it, and a
  # cluster admin can turn it off. A node that gave up its vote still takes writes.
  @integration @multi-node @cross-node
  Scenario: Votes leave slow disks by themselves while clients write (I-SF4, I-SF3, I-A7)
    Given a cluster of 5 nodes, of which node-4 and node-5 have fast disks, with hours that take seconds
    And four buckets, with splits, merges and moves by themselves turned off
    When clients write to all nodes all the time
    Then no vote moves for longer than the first wait
    When a cluster admin turns that on with kiseki-admin
    Then each shard gets two voters and a leader on fast disks, one shard after the other, and never has fewer than 3 voters
    And every object that was acknowledged is there at every node
    And the audit log says of each vote that the cluster itself asked for it, and what came of it

  # ADR-035 (2026-12-13 amendment): a drain that does not complete within
  # its bound is aborted, never pushed through. With the bound at zero the
  # control-plane leader aborts before the multi-step drain can finish, so
  # node-2 is never evicted. Replacements already made are kept, not
  # rolled back (§4), so a shard may hold 4 voters but never fewer than 3.
  @integration @multi-node @shard-mgmt @lemma:I-N6
  Scenario: A drain past its bound is aborted, not completed (ADR-035)
    Given a 7-node kiseki cluster of its own whose drains time out at once
    And a 6-shard namespace "drt" with leaders distributed across the cluster
    And every shard of the namespace has 3 voters and the other nodes as learners
    When the operator drains node-2
    Then the drain of node-2 is aborted without eviction
    And every shard of the namespace keeps at least 3 voters, seen from node-1
    And the audit log records node-2's drain as aborted (I-N6)

  # ADR-047 R3-13 (owner decision, 2026-12-26): a dead node can be forced out
  # although another one is away, which may lose acknowledged writes. Two
  # different cluster admins have to say so.
  @integration @multi-node @shard-mgmt
  Scenario: Two cluster admins force a dead node out while another one is away
    Given a 5-node mTLS kiseki cluster of its own
    And node-5 is dead and node-4 is away
    When the operator drains node-5
    And the cluster admin "ada" asks to force node-5 out
    Then the request shows that node-4 does not answer
    And the cluster admin "ada" may not approve it
    And node-5 is still a voter of the bootstrap shard
    When the cluster admin "bob" approves the request
    Then within 120 seconds node-5 is no voter of the bootstrap shard
    And the audit log names "ada" and "bob" before and after the removal
    When node-4 is back
    Then within 120 seconds node-5 is evicted
    And within 120 seconds the audit log says from when on the records of node-5 are missing

  # ADR-035, 2027-01-02: a node that is gone for good gives up its votes in the control plane and the audit
  # log too. Of four voters two can be down if one of them was evicted, and the cluster goes on.
  @integration @multi-node @cross-node
  Scenario: A node that was evicted no longer counts for the majority of the control plane (F-O8)
    Given a 4-node mTLS kiseki cluster of its own
    When the operator drains node-4
    Then within 120 seconds node-4 is evicted
    And node-4's server process exits on its own
    And within 60 seconds nodes 1, 2 and 3 alone vote in the control plane and the audit log
    When node-3 is killed for good
    Then within 60 seconds a cluster admin can change the cluster's settings, and it is on record

  # ADR-033 §4 (Phase B): the control-plane Raft group's apply hook
  # creates the new shard's per-shard Raft group locally on every
  # node — leader explicitly initializes membership after the
  # control-plane RecordSplit commits. Pins that gap closure: pre-#4
  # the new shard existed only on the calling node.
  # Split escalation (2026-12-15, option 1): a split writes the source
  # shard's group and the new shard's, so it must run where the source is
  # led, not wherever the control-plane leader happens to be. Before the
  # fix this failed whenever the two leaders differed; the scenario forces
  # them apart (test-only transfer-leader knob) on a cluster of its own.
  @integration @multi-node @shard-mgmt @cross-node
  Scenario: SplitShard succeeds when the source shard's leader does not lead the control plane (ADR-033 §4)
    Given a 3-node kiseki cluster of its own for split routing
    And a fresh single-shard lifecycle namespace created via admin HTTP
    And the lifecycle shard's leadership is moved off the control-plane leader
    When the admin calls SplitShard for the lifecycle shard via node-1 admin gRPC
    Then ListShards via node-1 admin gRPC reports both halves of the split
    And the split boundary GetShard reports is the full-width 256-bit midpoint, not the per-byte average

  # Also the I-L15 falsifier: the split reaches every node only through
  # the control-plane log, so each node must know the new shard by id.
  @integration @multi-node @shard-mgmt @cross-node @lemma:I-L15
  Scenario: SplitShard creates the new shard's per-shard Raft group on every node (ADR-033 §4)
    Given a 3-node kiseki cluster of its own for split routing
    And a fresh single-shard lifecycle namespace created via admin HTTP
    When the admin calls SplitShard for the lifecycle shard via node-1 admin gRPC
    Then every node logged the apply hook registering the new shard locally
    And every node knows the split's new shard locally

  # ADR-033 §3a: the shard is cut at one position of its log, and no write
  # stops for longer than a client's retries. What the clients were told is
  # what every node has afterwards: nothing is lost, nothing deleted comes
  # back, nothing is there twice. Each client also reads every write of its
  # own on another node, with the token that it was given (I-V5).
  @integration @multi-node @shard-mgmt @cross-node @lemma:I-L17
  Scenario: A shard is split while clients write, replace and delete (I-L17, GH #223)
    Given a 3-node kiseki cluster of its own for split routing
    And a 3-shard namespace "split-under-load" with leaders distributed across the cluster
    When clients write, replace and delete objects on every node while the admin splits each of the namespace's shards, and a new one
    Then ListShards via node-1 admin gRPC reports both halves of the split
    And every node has exactly the objects that the clients were told of

  # The restarted node opens the merged shards again, and finds what they gave
  # away in the one that took it.
  @integration @multi-node @shard-mgmt @cross-node @lemma:I-L14
  Scenario: Shards are merged while clients write, replace and delete (I-L14, GH #338)
    Given a 3-node kiseki cluster of its own for split routing
    And a 7-shard namespace "merge-under-load" with leaders distributed across the cluster
    When clients write, replace and delete objects on every node while the admin merges three shards into one, splits it, and merges it back
    Then every node has exactly the objects that the clients were told of
    When the current leader is killed
    Then the killed node is restarted and rejoins the cluster
    And every node has exactly the objects that the clients were told of

  # Files are stored by appends that the server itself sends again when no
  # answer came; objects by intents, which a new leader puts in the log from
  # what the voters hold. Every write has a content of its own, so the log
  # shows whether it is there twice.
  @integration @multi-node @cross-node @lemma:I-L16
  Scenario: The leader stops while clients write (I-L16)
    Given a 3-node kiseki cluster of its own for split routing
    When clients write files and objects on every node while the leader is killed and restarted 3 times
    Then no write is in a node's log twice
    And every node has what the clients were told of

  # Every node finds that the name is free, or that it leads to the object the
  # client knows. The order of the log says whose write is made.
  @integration @multi-node @cross-node
  Scenario: Of conditional PUTs that race on all nodes one succeeds (GH #544)
    Given a 3-node kiseki cluster
    When clients race for 30 keys with a conditional PUT on every node, to create and then twice to replace
    Then exactly one PUT of each race succeeded and the others got 412
    And every node serves the content of the last winner of each key

  # A node that comes back without its disk has forgotten its votes and what it
  # acknowledged, so the groups let it do nothing before they have taken it in
  # again. Then it counts: with node-3 stopped every write needs its copy.
  @integration @multi-node @cross-node @lemma:I-L2
  Scenario: A node that lost its disk is taken in again (I-L2)
    Given a 3-node kiseki cluster of its own for split routing
    And a 3-shard namespace "lost-disk" with leaders distributed across the cluster
    When a client writes 20 objects and node-2 comes back with an empty disk
    Then every shard that the namespace needs, and the control plane, has node-2 as a voter again within 60 seconds
    And with node-3 stopped a client writes 20 more objects through node-1 and reads all of them on node-2

  # GH #99: `topology namespace-create` fans out the per-shard Raft
  # groups via the control-plane apply hook, but pre-fix NO node called
  # `initialize_membership` for them — every shard sat at
  # `leader_id=null` / `raft_members=[]`, so all writes to the namespace
  # 5xx'd with "leader unavailable". The @library cluster-formation
  # scenarios only assert the shard-MAP placement metadata (the assigned
  # `leader_node` field), never real per-shard raft leadership — which
  # is exactly why this slipped through to the GCP perf run.
  @integration @multi-node @shard-mgmt @cross-node
  Scenario: Multi-shard namespace-create elects a raft leader for every shard, distributed across nodes (GH #99, #101)
    Given a 3-node kiseki cluster
    When the admin creates a 6-shard namespace via admin HTTP
    Then every shard of that namespace elects a raft leader distributed across the cluster within 20s

  # === Catch-up replication under write volume (GH #255) ===
  #
  # GH #255: catch-up replication wedged PERMANENTLY when an
  # append_entries batch exceeded the hardcoded 128 MiB frame cap.
  # Committer `IncorporateIntents` entries embed full inline payloads
  # (up to DRAIN_BATCH_CAP=1000 intents × 4 KiB per entry); openraft
  # batches replication by entry COUNT only (max_payload_entries=300),
  # so a follower restarting after sustained inline-write volume
  # received catch-up frames of 178–190 MB. The receiver could not
  # drain the oversized body (stream desync) and closed; the leader
  # retried the SAME batch forever — no quorum ever recovered
  # (2026-06-11 GCP run, 1,591 rejections in 3 min, cluster destroyed).
  #
  # The fix byte-budgets replication reads
  # (`FjallRaftLogStore::limited_get_log_entries`, default 32 MiB per
  # batch) and converts the receiver to drain-and-reject (typed
  # per-RPC failure, connection survives). This scenario drives the
  # production shape end to end: high-volume 4 KiB inline writes, one
  # follower stopped mid-volume, more volume while it is down (the
  # leader's log grows ahead), restart — then asserts the follower
  # genuinely catches up (per-shard committed tip convergence) and
  # that NO node ever rejected an oversized Raft RPC.
  @integration @multi-node @cross-node @restart-recovery
  Scenario: Follower restarted under inline-write volume catches up without oversized Raft RPCs (GH #255)
    Given a 6-node kiseki cluster
    And the oversized Raft RPC rejection baseline is recorded
    And a 3-shard namespace "vol255" with leaders distributed across the cluster
    When 12000 distinct 4KB objects are written via S3 across the cluster
    And a follower member of the volume namespace is killed
    And 12000 more distinct 4KB objects are written via S3 across the cluster
    Then the killed node is restarted and rejoins the cluster
    And the restarted node catches up on every volume shard within 120s
    And no node recorded an oversized Raft RPC rejection

  # GH #102 (multi-shard native read AEAD-fail): not reproducible in this
  # harness — the native proxy assumes a uniform per-node data port
  # (`runtime.rs:2203`) but the harness binds random per-node ports, so
  # proxied writes wedge before reads can be exercised. Pinpointing #102
  # needs the real environment (uniform ports + real proxy); see the issue
  # for the GCP+trace plan. A native-proxy peer-list env var would unblock
  # a localhost multi-node repro — tracked separately.
