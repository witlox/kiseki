Feature: Authentication — mTLS, tenant identity, cluster admin IAM
  Data-fabric authentication via mTLS with per-tenant certificates
  signed by Cluster CA. Optional second-stage auth via tenant IdP.
  Cluster admin authenticates via Control Plane on management network.

  Background:
    Given a Kiseki cluster with Cluster CA "ca-root-001"
    And tenant "org-pharma" with certificate "cert-pharma-001" signed by "ca-root-001"
    And tenant "org-biotech" with certificate "cert-biotech-001" signed by "ca-root-001"

  # --- mTLS on data fabric (I-Auth1) ---
  # @unit scenarios moved to crate-level unit tests:
  #   - tcp_tls.rs: valid_tenant_cert_accepted, invalid_cert_not_trusted,
  #     expired_cert_rejected, tenant_mismatch_denied,
  #     cluster_admin_control_plane_accepted, cluster_admin_data_fabric_rejected
  #   - idp.rs: idp_configured_valid_token_accepted, idp_configured_missing_token_rejected,
  #     no_idp_config_mtls_only_sufficient
  #   - nfs_auth.rs: nfs_gateway_authenticates_client_to_tenant
  #   - s3_auth.rs: s3_gateway_resolves_access_key_to_tenant
  #   - advisory.rs: workflow_ref_is_opaque_128_bit, workflow_ref_hashable_for_table_lookup

  # --- Revocation and failing closed (I-Auth1, GH #339) ---
  #
  # A node configured with a CRL (KISEKI_CRL_PATH) consults it on its TLS
  # listeners, and a TLS listener that cannot be built stops the node
  # instead of serving plaintext. Until GH #339 the CRL path was parsed
  # and never read, and the S3, NFS and fabric listeners each fell back
  # to plaintext when their TLS config failed. Covered here: the start-up
  # check, the S3 listener, the two gRPC listeners (data path and
  # advisory), the advisory TCP stream and the native TCP-framed binding.
  # Not covered here: NFS over TLS and the fabric TCP-framed listener (it
  # also checks the peer's SAN role).
  @integration @lemma:I-Auth1
  Scenario: A node told to check revocation does not start without its CRL (I-Auth1)
    Given cluster mTLS material whose revocation list path does not exist
    When a 1-node mTLS cluster starts with that revocation list
    Then the node refuses to start
    And the same cluster starts once the revocation list setting is removed

  @integration @lemma:I-Auth1
  Scenario: The TLS listeners refuse a client certificate their CRL revokes (I-Auth1)
    Given a 1-node mTLS cluster whose CRL revokes client certificate serial 4242
    Then an S3 request over TLS with the revoked certificate is refused
    And an S3 request over TLS with an unrevoked certificate is answered
    And a data-path gRPC request over TLS with the revoked certificate is refused
    And a data-path gRPC request over TLS with an unrevoked certificate is answered
    And an advisory gRPC request over TLS with the revoked certificate is refused
    And an advisory gRPC request over TLS with an unrevoked certificate is answered
    And an advisory stream request over TLS with the revoked certificate is refused
    And an advisory stream request over TLS with an unrevoked certificate is answered
    And a native TCP-framed request over TLS with the revoked certificate is refused
    And a native TCP-framed request over TLS with an unrevoked certificate is answered

  # ADR-058: S3 over TLS takes a signature or a tenant's certificate, and
  # the tenant is the key's. The client is curl, which signs by itself. The
  # rows of D3 without a scenario are in crates/kiseki-gateway
  # (src/s3_identity.rs and tests/s3_tls.rs). Mutants: s3-identity-*.
  @integration @s3 @lemma:I-T1
  Scenario: A client uses S3 with an access key until the tenant's admin revokes it (I-Auth5, I-T1)
    Given a 3-node mTLS kiseki cluster
    When the admins of two tenants make S3 access keys with kiseki-admin
    Then a client that has only the first tenant's key stores an object and reads it from every node
    And every node takes a conditional write and a delete with that key
    And no node serves it without a key, with another secret, or to the other tenant's key
    When the first tenant's admin revokes that key with kiseki-admin
    Then every node refuses the key within 60 seconds, and still takes the tenant's other one

  # ADR-059 D1. Rights are asked for a name, so an object's id is no way
  # in. What no name leads to is for the tenant's admin to name or remove.
  # Mutants: I-Acc2-*.
  @integration @s3 @lemma:I-T1 @lemma:I-Acc2
  Scenario: An object is reached by its name, and the tenant's admin can name one that has none (I-Acc2)
    Given a 3-node mTLS kiseki cluster
    When a tenant replaces an S3 object with another one
    Then no node serves the replaced version by its ETag, or removes anything by it
    And the admin of another tenant can neither list it, name it nor remove it
    When the tenant's admin gives the replaced version a name with kiseki-admin
    Then every node serves both versions by their names, and no object is without one

  # ADR-059 D6, D8. A key carries no identity yet, so what the bucket's list gives
  # `anyone` is what its holder may do. An object has the list that the bucket gave it
  # when it was made. Mutants: I-Acc2-server-asks-nobody.
  @integration @s3 @lemma:I-Acc2 @lemma:I-Acc5
  Scenario: Every node answers a read by the rights that the tenant's admin has set (I-Acc2, I-Acc5)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And the tenant stores another one there, which only an identity may read
    Then within 60 seconds every node serves the first, hides the other, and refuses a listing
    When the tenant's admin lets anyone list that bucket too
    Then within 60 seconds every node lists both, and refuses what is in the other
    When the tenant's admin lets only identities into that bucket
    Then within 60 seconds no node tells the tenant's key anything of what is there

  # The same over the mounted file system, whose kernel asks the server for each name
  # and each attribute. Mutants: I-Acc2-lookup-tells-without-asking,
  # I-Acc2-readdir-asks-nobody.
  @integration @native @lemma:I-Acc2 @lemma:I-Acc5
  Scenario: A mounted bucket shows what its rights let anyone see (I-Acc2, I-Acc5)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And a client mounts that bucket from each node
    And the tenant stores another one there, which only an identity may read
    Then within 60 seconds every mount reads the first, hides the other, and refuses a listing
    When the tenant's admin lets anyone list that bucket too
    Then within 60 seconds every mount lists both with their size, and refuses what is in the other
    When the tenant's admin lets only identities into that bucket
    Then within 60 seconds no mount tells anything of what is there

  # Mutants: I-Acc3-no-change-is-refused.
  @integration @native @lemma:I-Acc3 @lemma:I-Acc5
  Scenario: Nobody changes what is in a mounted bucket without the right to (I-Acc3, I-Acc5)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And a client mounts that bucket from each node
    And the tenant's admin lets anyone read what is in that bucket, and no more
    Then within 60 seconds every mount refuses every change, and nothing has changed
    When the tenant's admin lets anyone make and remove files there, and list them
    Then within 60 seconds programs on every mount write one file, and have files of their own
    And no program changes the file that was there, which keeps the list it was made with

  # The same for whole objects. Mutants: I-Acc3-a-put-asks-nobody,
  # I-Acc3-anybody-starts-an-upload.
  @integration @s3 @lemma:I-Acc3
  Scenario: Nobody stores an object without the right to (I-Acc3)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And the tenant's admin lets anyone read that bucket and add to it, and no more
    Then within 60 seconds every node takes new objects, and refuses to replace or remove one
    When the tenant's admin lets anyone write what is made there from now on
    Then within 60 seconds what every node takes can be replaced through every node
    When the tenant's admin no longer lets anyone add to that bucket
    Then within 60 seconds every node replaces those, takes no new one, and leaves the others

  # ADR-059 D8. A bucket that nobody set rights for is open to nobody, whether its tenant
  # has an identity provider, has none any more, or never had one. Mutant:
  # I-Acc2-unset-is-open.
  @integration @s3 @lemma:I-Acc2 @lemma:I-Acc3
  Scenario: A bucket without rights is open to nobody (I-Acc2, I-Acc3)
    Given a 3-node mTLS kiseki cluster
    When an operator makes a bucket for a tenant whose admin has said nothing
    Then no node lets the tenant's key do anything there
    When the tenant's admin enters an identity provider
    And the tenant's admin removes the identity provider
    Then no node lets the tenant's key do anything there
    When the tenant's admin lets anyone read, list and add to that bucket
    Then within 60 seconds every node takes an object there, and serves it

  # ADR-059 D3: the native API takes a token of the tenant's provider, and asks again at
  # each request whether it holds. Mutants: I-Acc1-token-ignored,
  # I-Acc1-wrong-token-is-nobody, I-Acc1-token-frame-ignored,
  # I-Acc1-listener-drops-the-office, I-Acc1-objects-by-nobody.
  @integration @lemma:I-Acc1 @lemma:I-Acc2 @lemma:I-Acc3
  Scenario: Whoever shows a token is who it says, for as long as it holds (I-Acc1)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And the tenant's identity provider vouches for Alice, whom the admin lets read there
    Then within 60 seconds every node serves Alice, over gRPC and over framed TCP
    And no node serves Bob, or somebody who shows no token
    And no node takes a token that is forged, over, or for another service, tenant or issuer
    And over both Alice stores, reads and removes what is hers, and Bob nothing
    And every node knows the tenant's admin by the certificate, and takes no token beside it
    When the tenant's admin ends the sessions of that provider
    Then within 60 seconds no node takes Alice's token, and every node takes one that is issued later

  # ADR-060 D2 and D6: a read pin gives nobody a right, and the tenant's admin says whether a
  # bucket takes any. Mutant: I-V4-nothing-is-set.
  @integration @lemma:I-V4 @lemma:I-Acc3
  Scenario: Whoever reads by a pin needs the right now, and the admin can allow no pins (I-V4)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And the tenant's identity provider vouches for Alice, whom the admin lets read there
    Then within 60 seconds every node serves Alice, over gRPC and over framed TCP
    And over both Alice reads by a pin what she has replaced, and Bob nothing
    When the tenant's admin allows no read pins of the bucket
    Then within 60 seconds no node makes a pin of it, or answers by the one that is there

  # A right can be a group's, and the provider says who is in it.
  # Mutant: I-Acc1-no-groups-in-a-token.
  @integration @lemma:I-Acc1 @lemma:I-Acc2
  Scenario: A team has the rights that the tenant's admin gives it (I-Acc1, I-Acc2)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And the tenant's identity provider vouches for a team, whom the admin lets read there
    Then within 60 seconds every node serves whoever is in the team, and nobody else

  # ADR-059 D2: where the operator permits a provider's host, its keys change without the
  # admin. A follower has the leader ask. Mutants: I-Acc1-only-the-leader-asks,
  # I-Acc1-no-key-is-asked-for.
  @integration @lemma:I-Acc1
  Scenario: The cluster learns of a provider's new signing key by itself (I-Acc1)
    Given a 3-node mTLS kiseki cluster that may fetch keys from the tenant's identity provider
    When a tenant stores an S3 object that every node serves
    And the tenant's admin has the keys of that provider fetched, and lets Alice read there
    Then within 60 seconds every node serves Alice, over gRPC and over framed TCP
    And a node that does not lead the control plane refuses a key that the provider does not have
    When that provider signs with another key, and tells nobody
    Then within 90 seconds such a node serves Alice with what that key signs, and so does every node
    And the cluster has that key, and the one before it counts no more

  # ADR-059 D4: over S3 a token is traded for a short-lived key, as the AWS tools do by
  # themselves. Nothing of the key is stored. Mutants: I-Acc1-any-key-of-a-session,
  # I-Acc1-sessions-never-end, I-Acc1-s3-key-is-nobody.
  @integration @s3 @lemma:I-Acc1
  Scenario: An S3 client trades a token for a key, and is whom the token names (I-Acc1)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And the tenant's identity provider vouches for Alice, whom the admin lets read there
    Then within 60 seconds every node gives Alice an S3 key for her token, which every node serves
    And Bob's S3 key does not open the object, nor Alice's without its session token
    And Alice stores an object with her S3 key on every node, and Bob does not with his
    When the tenant's admin ends the sessions of that provider
    Then within 60 seconds no node serves an S3 key of Alice's, or gives one for that token

  # ADR-059 D9: a policy narrows what the lists give, for every protocol. Mutants:
  # I-Acc4-policy-is-not-kept, I-Acc4-policy-is-not-asked.
  @integration @s3 @lemma:I-Acc4
  Scenario: A bucket's policy narrows what its list gives, over S3, the native API and a mount (I-Acc4)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And the tenant's identity provider vouches for Alice, whom the admin lets read there
    Then within 60 seconds every node serves Alice, over gRPC and over framed TCP
    When the admin sets a policy for the bucket that denies Alice that object, and allows the rest
    Then within 60 seconds Alice opens another object there, but not that one, over S3, the native API and a mount
    When the admin sets a policy that lets every identity do everything
    Then within 60 seconds every node serves Alice that object again, and nobody serves it to Bob
    And a policy that is not understood is refused, and changes nothing until the policy is removed

  # ADR-059 D9: S3's own calls for a policy, for whom the rights let. The leader decides, and
  # any node takes the call. Mutants: I-Acc4-leader-is-not-asked,
  # I-Acc4-policy-is-anybodys.
  @integration @s3 @lemma:I-Acc4
  Scenario: Whoever may change a bucket's rights sets its policy over S3 (I-Acc4)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And the tenant's identity provider vouches for Alice, whom the admin lets change the rights there
    Then within 60 seconds Alice sets, reads and removes the bucket's policy over S3, on every node
    And Bob does none of it, and reads nothing of what it says
    When Alice sets a policy over S3 that denies her that object
    Then within 60 seconds no node serves Alice that object, over S3 and the native API
    And the admin finds that policy, and the list as it was

  # ADR-059 D3, D11: a mount is one identity, that of the token file it was started with,
  # for as long as that file has a token of the same one. Mutants: I-Acc1-any-token-in-the-file,
  # I-Acc1-token-file-read-once, I-CC12-token-hides-the-shred.
  @integration @lemma:I-Acc1
  Scenario: A mount is whom its token file names, and stays that one (I-Acc1)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And the tenant's identity provider vouches for Alice, whom the admin lets read there
    Then within 60 seconds every node serves Alice, over gRPC and over framed TCP
    And a mount with Alice's token reads the object, and one with Bob's or with none does not
    When Bob's token is put in the file of Alice's mount
    Then that mount goes on as Alice
    When the tenant's admin ends the sessions of that provider
    Then within 60 seconds the mount is refused, and goes on once its file has a new token
    When a program has written what it has not synced there, and one on another mount of hers
    And the keys of that mount's tenant are destroyed
    Then within 90 seconds neither mount's client has what was written, and both say why

  # ADR-059 D5: the mode, the owner and the group that a mount shows are worked out from the
  # rights list, and `chmod` and `chown` change that list, which every protocol goes by.
  # A list stays with its file. Mutants: I-Acc7, I-Acc7-mode-is-not-sent,
  # I-Acc7-a-made-mode-is-dropped.
  @integration @s3 @lemma:I-Acc7
  Scenario: A file's mode and owner are a view of its rights, on a mount and over S3 (I-Acc7)
    Given a 3-node mTLS kiseki cluster
    When a tenant stores an S3 object that every node serves
    And the tenant's identity provider vouches for people who may read what others make there
    Then within 60 seconds Alice and Bob each have a mount of it, on a node of their own
    When Alice makes a file there for herself, and one that she says nothing about
    Then Bob is shown whose they are, and opens only the second, on his mount and over S3
    When Alice opens the first to everybody by its mode, and closes the second
    And she renames both and back, and writes them anew, on her mount and over S3
    Then Bob opens only the first, on his mount and over S3, and changes the mode of neither
    When Alice gives the first to Bob, with the client's tool
    Then it is his on both mounts, and he closes it to her

  # ADR-059 D3: over NFS a client is whom its certificate names, which the client's tool made
  # from a token of the tenant's provider. The number that a client sends decides nothing.
  # Mutants: I-Acc1-nfs-has-no-passes, nfs-pass-is-anybody.
  @integration @lemma:I-Acc1
  Scenario: An NFS client is whom the token names that its certificate was made from (I-Acc1)
    Given a 3-node mTLS kiseki cluster of its own
    When the identity provider of the tenant that NFS serves vouches for people who may add files
    Then within 60 seconds Alice and Bob each make a file over NFS, with a certificate from a token
    And each reads their own over NFS at every node, and can do nothing to the other's
    And a machine of that tenant that shows no identity reads and makes nothing there
    And every node's data server takes her certificate too
    When the tenant's admin ends the sessions of that provider
    Then within 60 seconds no NFS server takes her certificate, and all take one from a new token

  # The same with Kerberos, which tells the users of one machine apart: the machine's certificate says of
  # which tenant they are, and each ticket who.
  # Mutants: I-Acc1-nfs-has-no-tickets, I-Acc1-ticket-of-an-ended-login.
  @integration @lemma:I-Acc1
  Scenario: Each user of an NFS client is whom their Kerberos ticket names (I-Acc1)
    Given a 3-node mTLS kiseki cluster of its own
    When the identity provider of the tenant that NFS serves has a Kerberos realm, and people may add files
    Then within 60 seconds Alice and Bob each make a file over NFS from one machine, with a ticket
    And each reads their own with it at every node, and can do nothing to the other's
    And with a certificate from a token Alice is the same person
    And a machine of that tenant that shows no identity reads and makes nothing there
    And every node's data server takes her ticket too
    When the tenant's admin ends the sessions of that provider
    Then within 60 seconds no NFS server takes her ticket, and all take one from a new login

  # Whom the tenant's settings let make a bucket, and what the bucket lets others do
  # from its first moment (ADR-059 D6, D8). Mutants: I-Acc3-anybody-makes-a-namespace,
  # I-Acc3-a-new-namespace-has-no-list.
  @integration @s3 @lemma:I-Acc3 @lemma:I-Acc5
  Scenario: Buckets are made by whom the tenant's admin lets, and are theirs from the start (I-Acc3, I-Acc5)
    Given a 3-node mTLS kiseki cluster
    When a tenant whose admin has said nothing asks each node for a bucket
    Then every node refuses it, and shows no bucket
    When the tenant's admin lets anyone make buckets, in which anyone may list and no more
    Then a bucket made through one node is on every node, lets nobody store, and is made once
    And nobody removes that bucket without the right to, and whoever has it is told that it is not built

  # The Raft port carries the control plane, every shard group and the
  # intent/watermark aux channels (ADR-041). Until GH #339 it was
  # plaintext and unauthenticated: any host that reached it could speak
  # Raft. It now requires mTLS with a storage-node certificate
  # (spiffe://cluster/fabric/<id>); a tenant certificate signed by the same
  # cluster CA is refused. The accepted case is the discriminating one: a
  # plaintext listener cannot complete the handshake.
  @integration @lemma:I-Auth1
  Scenario: The Raft port speaks only mTLS with storage-node certificates (I-Auth1)
    Given a 3-node mTLS cluster started for this scenario
    Then a Raft connection over TLS with a storage-node certificate is accepted
    And a Raft connection over TLS with a tenant certificate is refused

  # ADR-025: StorageAdminService is for cluster admins only, authenticated
  # by a certificate with the admin OU; tenant admins cannot reach it
  # (I-T4). I-A6: every tuning change is audited with parameter name, old
  # value, new value, timestamp and admin identity. Until 2026-12-17 the
  # service had no authorization check and SetTuningParams wrote only a
  # tracing line.
  @integration @lemma:I-A6
  Scenario: Tuning is for cluster admins, and each change is audited with the admin's identity (I-A6)
    Given a 1-node mTLS cluster started for this scenario
    Then SetTuningParams with a tenant certificate is refused as PERMISSION_DENIED
    When cluster admin "ops-alice" raises rebalance_rate_mb_s by 60 over mTLS
    Then node-1's audit log records that change by "CN=ops-alice"

  # ADR-025 §H5, D29f (owner, 2026-12-18): the SRE roles' OU strings are
  # the role names, each with a closed table of RPCs. `sre-on-call` is
  # read-only; `sre-incident-response` adds TriggerScrub and RepairChunk;
  # every other RPC is for cluster admins only.
  @integration
  Scenario: SRE certificates reach only their role's StorageAdminService RPCs (D29f)
    Given a 1-node mTLS cluster started for this scenario
    Then an sre-on-call certificate reads ClusterStatus
    And an sre-on-call certificate is refused SetTuningParams and TriggerScrub as PERMISSION_DENIED
    And an sre-incident-response certificate is not refused TriggerScrub
    And an sre-incident-response certificate is refused SetTuningParams as PERMISSION_DENIED

  # Escalation 2026-12-20 (D-ADV-1): the data listener admits any
  # cluster-CA certificate, so every service on it must check its caller.
  # LogService is node-internal, AdminService is a cluster admin's, and the
  # node's own KeyManagerService applies the keyserver's role table.
  @integration
  Scenario: A tenant certificate reaches no node-internal service on the data port
    Given a 1-node mTLS cluster started for this scenario
    Then a tenant certificate is refused LogService SetMaintenance as PERMISSION_DENIED
    And a tenant certificate is refused AdminService RestoreSnapshot as PERMISSION_DENIED
    And a tenant certificate is refused KeyManagerService RotateSystemKey as PERMISSION_DENIED
    And a fabric node certificate is not refused LogService ReadDeltas
    And a cluster admin certificate is not refused AdminService CreateSnapshot

  # D38b S1 (owner D38a, D38c-a): with KISEKI_MGMT_ADDR set, the cluster
  # management services (ControlService, KeyManagerService, AdminService,
  # StorageAdminService) move to their own listener and keep their guards.
  # LogService is node-internal data-plane traffic and stays on the data
  # listener. Unset, everything shares the data listener (the scenarios
  # above).
  @integration
  Scenario: A separate management listener takes the cluster management services
    Given a 1-node mTLS cluster with a separate management listener
    Then a cluster admin reads ClusterStatus on the management listener
    And the data listener serves neither StorageAdminService nor KeyManagerService
    And a tenant certificate is refused KeyManagerService RotateSystemKey on the management listener
    And a fabric node certificate is not refused LogService ReadDeltas

  # --- Post-quantum key exchange on the data fabric (A-R2, RFC 8446 §4.2.8) ---
  #
  # Assumption A-R2 defers post-quantum readiness as future work. That
  # holds for signatures and for the at-rest envelope, where exposure
  # only begins once a quantum computer exists. It does NOT hold for
  # key exchange: an adversary recording fabric traffic today decrypts
  # it retroactively when one arrives ("harvest now, decrypt later").
  #
  # rustls's aws-lc-rs provider already ships the hybrid group
  # X25519MLKEM768 (ML-KEM-768 / FIPS 203 concatenated with classical
  # X25519, so the handshake is no weaker than X25519 alone even if
  # ML-KEM falls). It is gated behind `prefer-post-quantum`, a rustls
  # DEFAULT feature — which `default-features = false` silently drops,
  # demoting the hybrid group to last rather than removing it. The
  # rustls server picks the first client-offered group it supports, and
  # both fabric ends are kiseki, so a dropped feature makes the whole
  # cluster fall back to classical X25519 with ML-KEM linked in but
  # never used. That is precisely the state this scenario found.
  #
  # Crate-level counterpart: kiseki-transport/tests/rfc8446_contract.rs
  #   s4_2_8_hybrid_ml_kem_codepoint_pinned
  #   s4_2_8_hybrid_ml_kem_is_the_preferred_kx_group
  #   s4_2_8_mtls_handshake_negotiates_hybrid_ml_kem
  @unit @smoke
  Scenario: Fabric mTLS negotiates hybrid post-quantum key exchange (A-R2)
    Given two Kiseki fabric nodes with mTLS material from the Cluster CA
    When a fabric mTLS handshake completes between the two nodes
    Then the negotiated key-exchange group is "X25519MLKEM768"
    And both peers report the same negotiated key-exchange group
    And the hybrid group is offered first in the client's preference order
    And the session carries application bytes end to end
