Feature: Key Management — Two-layer encryption, key lifecycle, crypto-shred
  The Key Management context manages all key material across two layers:
  system keys (cluster admin via system key manager) and tenant key
  wrapping (tenant admin via tenant KMS). Handles rotation, epoch
  management, crypto-shred orchestration, and audit of key events.

  Background:
    Given a Kiseki cluster with a system key manager
    And system master key "sys-mk-001" in epoch 1
    And tenant "org-pharma" with tenant KMS at "kms.pharma.internal"
    And tenant KEK "pharma-kek-001" in epoch 1

  # --- At rest ---

  # I-K1, falsified at the device. A marker is written through the S3
  # gateway in an inline-size and a chunk-size object; after a graceful
  # stop every byte under the server's data dir is scanned for it. The
  # scan also requires the large object to have reached disk, so an empty
  # data dir cannot pass. Mutant: verification/mutants/I-K1.patch (the Rev 2 seal stores the plaintext).
  @integration @lemma:I-K1
  Scenario: No plaintext reaches a device (I-K1)
    When a client S3 PUTs an inline-size and a chunk-size object carrying a plaintext marker
    Then after the server stops, no file under its data dir contains the marker

  # I-L7, falsified at the device (#340, D26e). Object names and content
  # types belong to a delta's tenant-encrypted part, and the composition
  # store that the delta is applied to holds them on the device too. A marker
  # goes in on every path that writes a name: S3, a multipart completion, an
  # NFS create and a rename. The listing after the restart shows the store
  # kept the names; the scan shows it kept none in clear. The scan of a
  # follower and of a pulled shard base is in multi-node-raft.feature.
  # Mutant: verification/mutants/I-L7.patch.
  @integration @lemma:I-L7
  Scenario: No object name reaches a device unsealed (I-L7)
    When a client S3 PUTs an object whose name and content type carry a marker
    And a client completes a multipart upload whose name carries the marker
    And an NFS client creates a file whose name carries the marker and renames another
    And the storage node restarts
    Then S3 lists the marked names written by s3, multipart, nfs
    And after the server stops, no file under its data dir contains the object name

  # I-L7: without the tenant's key a name is neither found nor missing. The
  # node holds tenant keys for 5 s; with the keyserver gone it says "retry" on
  # every surface, and never "no such object". Mutant:
  # verification/mutants/I-L7-nfs-names-outlive-key.patch (NFS answers from
  # the names it keeps in memory).
  @integration @lemma:I-L7
  Scenario: A name whose key is missing is not a missing object (I-L7)
    Given a storage node that holds tenant keys for 5 seconds and caches no plaintext
    When a client S3 PUTs an object whose name and content type carry a marker
    And an NFS client creates a file whose name carries the marker and renames another
    And the node's keyserver stops
    Then once the tenant keys have expired every lookup by name asks for a retry
    When the node's keyserver starts
    Then S3 lists the marked names written by s3, nfs

  # I-K2, falsified on the wire. A dedicated 3-node cluster with plaintext
  # transport routes every Raft and fabric hop through a recording
  # forwarder; the same marker objects are written to node-1. The step
  # requires at least the large object's size to have crossed, so a tap
  # that saw no replication cannot pass. Mutant: verification/mutants/I-K2.patch (the Rev 2 seal stores the plaintext).
  @integration @multi-node @lemma:I-K2
  Scenario: No plaintext crosses between nodes (I-K2)
    Given a 3-node kiseki cluster whose inter-node traffic is recorded
    When a client S3 PUTs the plaintext-marker objects to node-1
    Then no byte that crossed between nodes contains the marker

  # GH #109, fail closed. A storage node gets the system master key only
  # from kiseki-keyserver, over mTLS with its fabric certificate; there is
  # no built-in key. With the keyserver down at boot the node gives up
  # waiting (1 s here, 45 s by default) and comes up NOT READY: /health
  # answers 503 and data is refused with a retriable 503. When the
  # keyserver starts, the node fetches the key in the background and
  # serves. Mutant: hand the gateway a constant key at boot.
  @integration @smoke
  Scenario: A storage node without its master key is not ready and refuses data
    Given a storage node whose keyserver is down at boot
    Then the node's health endpoint reports not ready
    And an S3 PUT to the node is refused as unavailable
    When the node's keyserver starts
    Then the node's health endpoint reports ready within 30 seconds
    And an S3 PUT to the node succeeds

  # I-K4, falsified on a running node (GH #332, ADR-003 Rev 2). The node
  # holds tenant keys for 5 s and caches no plaintext. A chunk-size object
  # is written and read back, so the read path works; then the keyserver
  # stops. The node keeps its master key (#109: it stays ready), but once
  # its tenant keys expire a read of the same object must be refused:
  # holding the master key does not open a tenant's data. Under ADR-003
  # Rev 1 the master key alone opened every chunk, so the read would
  # succeed. Mutant: verification/mutants/I-K4.patch (the gateway sealing
  # and opening with the Rev 1 calls).
  @integration @lemma:I-K4
  Scenario: Holding the master key does not open a tenant's data (I-K4)
    Given a storage node that holds tenant keys for 5 seconds and caches no plaintext
    When a client S3 PUTs a chunk-size object and reads it back
    And the node's keyserver stops
    Then the node's health endpoint still reports ready
    And once the tenant keys have expired an S3 GET of the object is refused as unavailable
    And an S3 PUT to the node is refused as unavailable

  # I-K15, on a running node. The node holds tenant keys for 5 s (the
  # TTL the verified `cache_ttl_valid_secs` admits) and caches no
  # plaintext. The tenant is crypto-shredded at the keyserver, which stays
  # up; once the cached KEK expires, the refetch is refused and so is the
  # read. A cache that held the KEK past its TTL would keep serving.
  # Mutant: verification/mutants/I-K15.patch (the cache admits a day-long
  # TTL without the kernel).
  @integration @lemma:I-K15
  Scenario: A crypto-shred takes effect within the tenant key TTL (I-K15)
    Given a storage node that holds tenant keys for 5 seconds and caches no plaintext
    When a client S3 PUTs a chunk-size object and reads it back
    And the tenant's keys are shredded at the node's keyserver
    Then within 10 seconds an S3 GET of the object is refused

  # I-CC12, on a real mount. A program has read a file, so its content sits
  # in the client machine's page cache, where no server can take it back.
  # The client asks its gateway about the tenant's key every second here
  # (30 s by default) and may be cut off for 300 s, so only the answer
  # "destroyed" explains a refusal this soon.
  # The program also maps the file: a mapped page is shown without asking
  # the client, so only dropping the pages takes it away.
  # Mutants: verification/mutants/I-CC12.patch (a destroyed key asks for no
  # wipe), I-CC12-pages-kept.patch (the kernel keeps its pages),
  # I-CC12-kernel-keeps-names.patch (and its names) and
  # I-CC12-freed-memory-kept.patch (the client frees without overwriting).
  @integration @lemma:I-CC12
  Scenario: A crypto-shred takes the tenant's content out of a mounted client (I-CC12)
    Given a storage node that holds tenant keys for 5 seconds and caches no plaintext
    And a client mount that asks about the tenant's key every second and may be cut off for 300 seconds
    When a program writes a file on the mount and reads it back
    And it has written to another file that it has not synced
    Then the client's memory has the file's name and the unsynced content
    When the tenant's keys are shredded at the node's keyserver
    Then within 10 seconds the mount refuses the file's content
    And the kernel has dropped the file's name
    And the file is gone from the mount
    And the client's memory has neither the file's name nor its content

  # Over TLS the connections have the content as well: each keeps the end of
  # the last answer that it decrypted.
  # Mutant: verification/mutants/I-CC12-wipe-keeps-the-connections.patch.
  @integration @lemma:I-CC12
  Scenario: A crypto-shred takes the content out of a client that is mounted over TLS (I-CC12, I-Auth1)
    Given a storage node with TLS that holds tenant keys for 5 seconds and caches no plaintext
    And a client mount over TLS that asks about the tenant's key every second and may be cut off for 300 seconds
    When a program writes a file on the mount and reads it back
    And it has written to another file that it has not synced
    Then the client's memory has the file's name and the unsynced content
    When the tenant's keys are shredded at the cluster's keyserver
    Then within 10 seconds the mount refuses the file's content
    And the kernel has dropped the file's name
    And the client's memory has neither the file's name nor its content

  # The other half: a client that cannot hear of a shred drops the content
  # by itself, and not before its limit (I-CC6).
  # Mutant: verification/mutants/I-CC12-cut-off-client-keeps.patch.
  @integration @lemma:I-CC12
  Scenario: A mounted client that is cut off drops the content at its limit (I-CC12, I-CC6)
    Given a storage node that holds tenant keys for 5 seconds and caches no plaintext
    And a client mount that asks about the tenant's key every second and may be cut off for 5 seconds
    When a program writes a file on the mount and reads it back
    And the storage node stops
    Then the mount shows the file's content for 3 more seconds and refuses it within 10
    And the kernel has dropped the file's name
    And the client's memory has neither the file's name nor its content
    When the storage node starts again
    Then within 30 seconds the mount shows the file's content again

  # D26a (owner, 2026-12-18): the tenant admin shreds its own tenant. A
  # cluster admin may shred one only as break-glass: at once if the tenant
  # acknowledges, otherwise after a second admin's approval and a window
  # (24 h; 2 s here) in which the tenant may object. The request lives in
  # the keyserver's tenant key group, so nothing outside it can skip a step.
  # Mutants: the proposer approving, a cross-tenant shred, and ignoring the
  # window each fail `keyserver_binary.rs`'s end-to-end test.
  @integration
  Scenario: Only the tenant shreds itself; a break-glass shred needs the tenant or a second admin and the window (D26a)
    Given a keyserver with a 2 second break-glass window holding keys for tenants bg-a, bg-b and bg-c
    Then no storage node, cluster admin, other tenant or workload of the tenant can shred tenant bg-a
    When cluster admin "alice" proposes a break-glass shred of tenant bg-a because "court order 17"
    Then the break-glass shred cannot run
    And its proposer "alice" cannot approve the break-glass shred
    When cluster admin "bob" approves the break-glass shred
    Then the break-glass shred cannot run
    When the break-glass window has passed
    Then the break-glass shred runs as a force override
    And tenant bg-a's keys are gone
    When cluster admin "alice" proposes a break-glass shred of tenant bg-b because "suspected compromise"
    And tenant bg-b objects to the break-glass shred
    Then cluster admin "bob" cannot approve the break-glass shred
    When the break-glass window has passed
    Then the break-glass shred cannot run
    And tenant bg-b still has its keys
    When cluster admin "alice" proposes a break-glass shred of tenant bg-c because "offboarding"
    And tenant bg-c acknowledges the break-glass shred
    Then the break-glass shred runs acknowledged
    And tenant bg-c's keys are gone

  # D26a through the operator CLI: `kiseki-admin keys break-glass` drives
  # the same RPCs, each party with its own certificate. Before 2026-12-19
  # the CLI had no keyserver client, and its `keys shred` recorded a shred
  # that destroyed nothing (D26a-iii).
  @integration
  Scenario: An operator runs a break-glass shred with kiseki-admin (D26a)
    Given a keyserver with a 2 second break-glass window holding keys for tenants cli-a, cli-b and cli-c
    When cluster admin "alice" proposes a break-glass shred of tenant cli-a because "offboarding" with kiseki-admin
    And tenant cli-a acknowledges the break-glass shred with kiseki-admin
    And cluster admin "bob" executes the break-glass shred with kiseki-admin
    Then kiseki-admin reports the break-glass shred ran acknowledged
    And tenant cli-a's keys are gone
    When cluster admin "alice" proposes a break-glass shred of tenant cli-b because "court order 18" with kiseki-admin
    And cluster admin "bob" approves the break-glass shred with kiseki-admin
    And the break-glass window has passed
    And cluster admin "bob" executes the break-glass shred with kiseki-admin
    Then kiseki-admin reports the break-glass shred ran as a force override
    And tenant cli-b's keys are gone
    And tenant cli-c still has its keys

  # I-A7 (key lifecycle, route (a)): the keyserver is not a member of the
  # storage cluster, so it commits each record to that cluster's audit log
  # over mTLS before it shreds or rotates. That an unrecorded operation does
  # not run is shown by `keyserver_binary.rs`
  # (`no_key_is_rotated_or_shredded_when_it_cannot_be_recorded`).
  @integration @multi-node @cross-node @lemma:I-A7
  Scenario: A crypto-shred and a system key rotation are recorded in the storage cluster's audit log
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a keyserver recording in that cluster's audit log and holding keys for tenant ka-a
    When tenant ka-a's admin crypto-shreds the tenant with kiseki-admin
    And a cluster admin rotates the system key with kiseki-admin
    Then every node's audit log records the shred in tenant ka-a's trail and the rotation in the system trail, each requested and then applied

  # ADR-010 §3 and §4 (I-K5, I-C2b): the keyserver asks the storage cluster
  # which of the tenant's namespaces have to be retained and which are under a
  # hold, and `can_shred_with_compliance` decides. An override is said by all
  # who agree to the shred, and is on record. Without a node to ask it takes the
  # override too: `keyserver_binary.rs`. A HIPAA tag makes a hold of its own
  # (§2), so a tenant with that tag only is shredded, and the record says so.
  # Mutants: verification/mutants/I-K5-retained-shreds.patch (the function says
  # yes), I-K5-untagged.patch (the cluster forgets the tag) and
  # I-K5-break-glass-unasked.patch (the break-glass path does not ask).
  @integration @multi-node @cross-node
  Scenario: A tenant with data that has to be retained keeps its keys unless a hold covers the data (I-K5)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And a keyserver recording in that cluster's audit log and holding keys for tenant kept-a
    And tenant kept-a has a namespace with a GDPR tag
    Then tenant kept-a's admin cannot shred it, because the namespace is under no hold
    And a break-glass shred of tenant kept-a that the tenant acknowledges cannot run
    When a cluster admin sets a retention hold on tenant kept-a's namespace
    Then tenant kept-a's admin shreds it, and the hold is released again
    Given a keyserver recording in that cluster's audit log and holding keys for tenant kept-b
    And tenant kept-b has a namespace with a GDPR tag
    When a break-glass shred of tenant kept-b is proposed without the hold check
    Then it runs once tenant kept-b acknowledges that too, and the tenant's trail says so
    Given a keyserver recording in that cluster's audit log and holding keys for tenant kept-c
    And tenant kept-c has a namespace with a HIPAA tag
    Then tenant kept-c's admin shreds it, and the trail says that the tag's hold covers the data

  # I-K6, on a running node (GH #358). The node checks the keyserver's
  # epochs every second. The running node must take the new epoch without
  # a restart, and still read what it sealed under the old one; a node
  # booting after the rotation must hold both epochs again, from its boot
  # fetch alone (the restart turns the epoch checks off, so the watch
  # cannot fill in what boot missed), and read both objects. Mutant:
  # verification/mutants/I-K6.patch (a booting node fetches only the
  # current epoch, as before #358).
  @integration @lemma:I-K6
  Scenario: A master-key rotation loses no access, live or across a restart (I-K6)
    Given a storage node that checks its master key epochs every second
    When a client S3 PUTs an object "before-rotation"
    And the system master key is rotated on the keyserver
    Then within 10 seconds the node seals under the new epoch and holds 2 epochs
    When a client S3 PUTs an object "after-rotation"
    Then both objects read back intact
    When the storage node restarts with its epoch checks turned off
    Then within 10 seconds the node seals under the new epoch and holds 2 epochs
    And both objects read back intact

  # I-K6, ADR-003 "A node never goes back". A keyserver that lags, or was
  # restored from a backup, names an earlier epoch as the current one. The
  # node that runs changes nothing; the one that restarts has on its disk
  # which epoch it sealed under and which key that was, and waits for a
  # keyserver that has it, also after somebody rotated the restored one.
  # Mutants: I-K6-goes-back-while-it-runs (first half), I-K6-a-restart-goes-back
  # and I-K6-the-number-is-enough (second half).
  @integration
  Scenario: A keyserver restored from an older backup takes no node back (I-K6)
    Given a storage node that checks its master key epochs every second
    And a backup of the keyserver's data
    When the system master key is rotated on the keyserver
    Then within 10 seconds the node seals under the new epoch and holds 2 epochs
    When a client S3 PUTs an object "after-rotation"
    And the keyserver is restored from the backup
    Then for 5 seconds the node goes on sealing under the new epoch
    And the object "after-rotation" reads back intact
    When the storage node restarts and waits 3 seconds for its key
    Then the node's health endpoint reports not ready
    And an S3 PUT to the node is refused as unavailable
    When the restored keyserver is rotated, which makes another key of the node's epoch
    Then for 12 seconds the node's health endpoint still reports not ready
    When the keyserver has its newest data again
    Then the node's health endpoint reports ready within 30 seconds
    And the object "after-rotation" reads back intact

  # GH #358, the cross-node half. The shard leader seals; every other node
  # must open what it sealed, under the old epoch and the new one. The
  # chunk-size object reaches followers over the chunk fabric, the
  # inline-size one inside the Create delta (its Raft apply writes the
  # envelope), and both names arrive through the follower's hydrator. A
  # follower that never takes the new epoch cannot open the objects
  # sealed after the rotation.
  @integration @lemma:I-K6
  Scenario: Every node takes a master-key rotation and opens what another node sealed (I-K6)
    Given a 3-node kiseki cluster whose nodes check their master key epochs every second
    When the shard leader stores the object "cross-before"
    And the system master key is rotated on the cluster's keyserver
    Then within 10 seconds every node seals under the new epoch and holds 2 epochs
    And kiseki-admin shows the new epoch as current on every node, and the old one as held
    When the shard leader stores the object "cross-after"
    And the shard leader stores the object "inline-cross-after"
    Then within 20 seconds every other node reads all three objects intact

  # ADR-003, "Tenant KEK rotation". A node goes by the keys it has for the
  # tenant key TTL, 5 seconds here. The tenant's root stays, so the same
  # content is the same chunk, and the earlier keys stay, so what was stored
  # under them is read. A shred takes them all. Who else may not rotate:
  # `keyserver_binary.rs`. Mutants: verification/mutants/tenant-rotation-*.patch.
  @integration @multi-node @cross-node @lemma:I-K6 @lemma:I-A7
  Scenario: A tenant's key is rotated, and every node reads what was stored before and after
    Given a 3-node mTLS kiseki cluster whose nodes ask for tenant keys every 5 seconds
    And a tenant with a bucket
    And every node has stored objects for it, and an upload in parts has begun
    When the tenant's admin, and nobody else's, rotates the tenant's key with kiseki-admin
    Then once its keys have run out every node stores under the new key
    And content that is stored again is the same chunk, with its secret under the new key
    And the upload is completed, with a part under each key
    And every node reads what was stored before the rotation and after it
    And the tenant's own receiver gets the record of the rotation
    When all nodes start again
    Then every node reads what was stored before the rotation and after it
    When the tenant is shredded at the cluster's keyserver
    Then within 10 seconds no node reads anything of it, whichever key it was under

  # #365 (ADR-003 Rev 3, "Retiring an epoch"). Each node has fragments of
  # its own, so the old ones may go only when every node has the new ones and
  # can open them. A node that is away has no new key: nothing begins.
  @integration
  Scenario: The fragments under a retired system key are replaced on every node (#365)
    Given a 6-node kiseki cluster that hears of new keys every second
    And three large objects, of which 6 nodes have a part each
    And one of the nodes, not the leader, is stopped
    When a cluster admin rotates the system key and retires the old one
    Then for 8 seconds nothing is sealed again
    When the stopped node comes back
    Then within 150 seconds all their parts are under the new key, and none is left under the old one
    And every node reads the three objects
    And the servers say that nothing is left under the old key

  # The same with whole copies: each node replaces its own. The stopped node
  # has no copy of the first object, so no holder is missing: what stops it is
  # that a node without the new key could not read the object any more.
  @integration
  Scenario: The copies under a retired system key are replaced on every node (#365)
    Given a 4-node kiseki cluster that hears of new keys every second
    And three large objects, of which 3 nodes have a part each
    And the node that has no part of the first object is stopped
    When a cluster admin rotates the system key and retires the old one
    Then for 8 seconds nothing is sealed again
    When the stopped node comes back
    Then within 150 seconds all their parts are under the new key, and none is left under the old one
    And every node reads the three objects
    And the servers say that nothing is left under the old key

  # Small objects are in the log and in a store of their own on each member of
  # the shard. A log that still had the old bytes would put them back when a
  # node starts again.
  @integration
  Scenario: The logs and the small objects leave a retired system key on every node (#365)
    Given a 3-node kiseki cluster that hears of new keys every second
    And three small objects, which every node has
    When a cluster admin rotates the system key and retires the old one
    Then within 120 seconds every node has them under the new key, and no log has anything under the old one
    When every node starts again, one after the other
    Then for 5 seconds every node has them under the new key
    And every node reads the three small objects

  # Steps 6 and 7. Each node counts what its own disks have. The leader of the
  # control plane tells the keyservers once all of them have nothing.
  @integration
  Scenario: The keyservers hear when no node needs a retired system key any more (#365)
    Given a 3-node kiseki cluster that hears of new keys every second
    And three large objects, of which 3 nodes have a part each
    And one of the nodes, not the leader, is stopped
    When a cluster admin rotates the system key and retires the old one
    Then for 8 seconds no node says that nobody needs the old key
    When the stopped node comes back
    Then within 180 seconds every node says that no node has anything under the old key, and since when
    And within 5 seconds all their parts are under the new key, and none is left under the old one
    When that node starts once more
    Then for 45 seconds no node says that anybody has something, and it is so since the same time

  # Step 8. The keyserver asks all nodes itself before it destroys the key, and takes nobody's
  # word for another's.
  @integration
  Scenario: A retired system key is destroyed once every node says itself that it needs it no more (#365, I-A7)
    Given a 3-node mTLS kiseki cluster whose keyserver asks the nodes before it destroys keys
    And three large objects, of which 3 nodes have a part each
    When a cluster admin rotates the system key and retires the old one
    Then the old key cannot be destroyed, because "is not through"
    And within 180 seconds every node says that no node has anything under the old key, and since when
    When one of the nodes, not the leader, stops
    Then the old key cannot be destroyed, because "no answer from"
    When the stopped node comes back
    And a cluster admin destroys the old key, which succeeds within 120 seconds
    Then the keyserver has the old key no more, also after it has started again
    And the audit log says who destroyed it and why
    And every node starts without the old key, and reads the three objects

  # --- Crypto-shred ---

  # A crypto-shred: "A crypto-shred takes effect within the tenant key TTL (I-K15)" and "A
  # crypto-shred and a system key rotation are recorded in the storage cluster's audit
  # log", above, on running servers; that it cannot be undone:
  # kiseki-keymanager/tests/tenant_key_group.rs (shred_removes_keys_and_cannot_be_undone).

  # Not built (ADR-017, "Refcount decrement on crypto-shred"): the chunks of a tenant that is
  # shredded stay counted, and stored, for as long as nobody deletes its objects.
  @library @deferred-feature
  Scenario: The references of a shredded tenant no longer count
    Given "org-pharma" has chunks [c1, c2, c3] with refcounts [2, 1, 1]
    When the tenant admin performs crypto-shred for "org-pharma"
    Then refcounts for "org-pharma"'s references are decremented
    And a chunk that another tenant refers to too stays

  # With a retention hold: "A tenant with data that has to be retained keeps its keys
  # unless a hold covers the data (I-K5)", above, and "No node reclaims a deleted chunk
  # while a retention hold is in force (I-C2b)" (chunk-storage.feature).

  # Another tenant that shares a chunk still reads it: kiseki-gateway/tests/rev2_chunks.rs
  # (a_shred_leaves_a_shared_chunk_to_the_other_tenant).

  # --- KMS connectivity ---

  # Not built: sites do not copy each other's data yet (ADR-011).
  @library @deferred-feature
  Scenario: Tenant KMS reachable from federated site
    Given "org-pharma" has data at site-EU and site-CH
    And tenant KMS is at "kms.pharma.internal"
    When site-CH needs to decrypt "org-pharma" data
    Then site-CH contacts "kms.pharma.internal" over encrypted channel
    And obtains tenant KEK wrapping for the requested system DEK
    And decryption proceeds using the unwrapped DEK
    And the KMS connection is authenticated and encrypted end-to-end

  # --- Key audit ---
  # @unit "All key lifecycle events are audited" moved to crate-level unit
  # test in crates/kiseki-keymanager/src/store.rs
  # (key_lifecycle_events_produce_structured_audit_data).
  # Verifies KeyLifecycleEvent structs carry timestamp, actor, key_id,
  # event_type, and tenant_id fields — without ever including key material.

  # --- Failure modes ---

  # Without the key manager: "Holding the master key does not open a tenant's data (I-K4)"
  # and "A storage node without its master key is not ready and refuses data", above; a
  # member without a quorum gives out nothing: kiseki-keymanager/tests/tenant_key_group.rs
  # (a_member_cut_off_from_its_group_hands_out_no_keys). Nobody is alerted: there are no
  # alerts yet.

  # --- Edge cases ---

  # A rotation and a shred at the same time: kiseki-keymanager/tests/tenant_key_group.rs
  # (a_rotation_does_not_bring_back_what_is_shredded).
