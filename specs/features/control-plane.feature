Feature: Control Plane - Tenancy, IAM, policy, placement, federation
  The Control Plane provides the declarative API for tenancy, IAM, policy,
  placement, discovery, compliance tagging, and federation. Manages both
  cluster-level (cluster admin) and tenant-level (tenant admin) configuration
  with zero-trust boundary between them.

  Background:
    Given a Kiseki cluster managed by cluster admin "admin-ops"
    And tenant "org-pharma" managed by tenant admin "pharma-admin"

  # --- Organizations (ADR-025, amendment of 2027-01-02) ---

  # The client is kiseki-admin everywhere here. Also shown: no audit record has the name, which a
  # cluster admin types and which may say who the tenant is.
  @integration @multi-node @cross-node
  Scenario: An organization and its tags are the same on every node, and there after a restart (I-K9)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    When a cluster admin makes an organization with the HIPAA tag with kiseki-admin
    Then every node asked alone lists it with its name and its tag, and compression stays off for it
    When all three nodes are stopped and started again
    Then every node asked alone lists it with its name and its tag, and compression stays off for it
    And no audit record of any node has its name

  @integration @multi-node @cross-node
  Scenario: The name of an organization is given once
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    When two cluster admins make an organization of the same name at the same moment
    Then one of them gets a tenant's id, and the other is told that the name is taken
    And every node asked alone lists that name once, and nobody gets it later

  @integration @multi-node @cross-node
  Scenario: A tenant that nobody created works as one that has a record
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    When a tenant that nobody created gets a ceiling, makes a bucket, sets its rights and its quota, and stores an object
    Then every node stores another one, and kiseki-admin says that the tenant has no record and needs none

  @integration
  Scenario: One node alone keeps no organizations, and its tenants need none
    Given a storage node alone, with certificates
    Then it makes and lists no organization, and says that it keeps none
    And a tenant stores an object there all the same

  # I-T4: who asks and who answers is what their certificates say.
  @integration @multi-node @cross-node
  Scenario: A cluster admin asks for access with kiseki-admin, and the tenant's admin gives it (I-T4)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    And two tenants with a bucket and an object each
    When a cluster admin asks one tenant for access to its bucket, for two hours, with kiseki-admin
    Then that tenant's admin sees who asks for what, and no other tenant's admin does
    And neither the other tenant's admin nor the cluster admin can approve it
    When that tenant's admin approves it with kiseki-admin
    Then the cluster admin sees the approval with its end, and that bucket's namespace, and another cluster admin sees neither
    And retention-hold list shows a hold that the cluster admin sets on the bucket, and the one that a HIPAA tag makes

  # --- Namespaces ---

  # A new namespace and its shards: "Multi-shard namespace-create elects a
  # raft leader for every shard, distributed across nodes"
  # (multi-node-raft.feature). That the tags of the tenant count for all its namespaces:
  # "A tenant has its data compressed, except where HIPAA applies (I-K14)"
  # there.

  # Not built: a namespace has no affinity policy, and where its shards go does not ask for one.
  @library @deferred-feature
  Scenario: The shards of a namespace are placed by its affinity policy
    Given tenant admin creates namespace "patient-data" under "org-pharma"
    When the Control Plane processes the request
    Then the shard is placed on nodes per affinity policy

  # --- Federation ---

  @library
  Scenario: Register federation peer
    Given cluster admin registers site-CH as a federation peer to site-EU
    When the peering is established:
      | field              | value                       |
      | peer_site          | site-CH                     |
      | replication_mode   | async                       |
      | tenant_config_sync | yes                         |
      | data_replication   | ciphertext only             |
    Then tenant config and discovery metadata replicate async between sites
    And data replication carries ciphertext (no key material)
    And both sites connect to the same tenant KMS per tenant

  # Not built: nothing replicates data to another site, and no check asks for this tag.
  @library @deferred-feature
  Scenario: Data residency enforcement in federation
    Given org "org-pharma" has namespace "swiss-patients" tagged [swiss-residency]
    And the residency policy requires data to stay in Switzerland
    When data replication to site-EU is attempted for "swiss-patients"
    Then the replication is blocked
    And only data without residency constraints replicates

  @library
  Scenario: Tenant config sync across federated sites
    Given org "org-pharma" exists at both site-EU and site-CH
    When tenant admin updates a quota at site-EU
    Then the config change replicates async to site-CH
    And site-CH enforces the new quota after sync

  # --- Failure paths ---

  # Without the control plane nothing is made or changed, and reads go on for
  # seconds only (F-O8 in failure-modes.md; until 2026-12-28 the data path
  # went on). Checked in crates/kiseki-gateway/tests/rights_made.rs
  # (nothing_is_made_when_the_rights_are_not_known) and rights_change.rs
  # (nothing_changes_when_the_rights_are_not_known). Nobody is alerted: there
  # are no alerts yet.

  @library
  Scenario: Quota enforcement during control plane outage
    Given the Control Plane is unavailable
    And quotas are cached locally by gateways and native clients
    When writes continue
    Then quotas are enforced using last-known cached values
    And actual usage may drift slightly from quota during outage
    And reconciliation occurs when Control Plane recovers

  # --- Workflow Advisory policy (ADR-020) ---

  @library
  Scenario: Federation does NOT replicate advisory state
    Given "org-pharma" is federated across two sites with async config replication
    When a workflow is declared at site A
    Then the workflow handle and in-memory state are local to site A
    And no workflow_id is replicated to site B
    And profile allow-lists, hint budgets, and opt-out state (which are config) ARE replicated async
    And the advisory subsystem is independent per site

  # --- Audit visibility (I-A3) ---
  # The admin surface authenticates a token, not a tenant, so a `?tenant=`
  # audit query through it is an unattributable cross-tenant read. Refused
  # by default; KISEKI_AUDIT_CROSS_TENANT_READ is the operator opt-in and
  # is treated as a documented downgrade per the ADR-038 §D4.2 pattern.

  @integration @multi-node
  Scenario: Cluster admin cannot read tenant-scoped audit events by default (I-A3)
    Given a 3-node kiseki cluster
    When the cluster admin queries the audit log scoped to tenant "00000000-0000-0000-0000-00000000002a"
    Then the audit query is refused with HTTP 403
    And the refusal names the "KISEKI_AUDIT_CROSS_TENANT_READ" opt-in knob
    And a system-scoped audit query on the same node still succeeds
    And without a tenant's approval the same node refuses the record of an object

  # I-A3 falsifier: what a tenant stores never becomes audit text. The tenant
  # writes, reads, lists, leases and deletes objects whose names and bytes
  # carry a marker, another tenant asks for one by name, and the cluster admin
  # reads one's record. The step first waits for the records those produce, so
  # an empty log cannot pass, and then searches the records and the files of
  # every node. Mutant: verification/mutants/I-A3.patch (a plain string becomes
  # audit text, and the native read records the name it was asked for).
  @integration @multi-node @cross-node @lemma:I-A3
  Scenario: No audit record holds what a tenant stores or what it is called (I-A3)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    When a tenant writes, reads, lists, leases and deletes objects whose names and bytes carry a marker
    And another tenant asks for one of them by its name and is refused
    And the cluster admin reads the record of one of them
    Then every node's audit log holds the lease, the refusal and the admin's read
    And no audit record and no file of any node contains the marker

  # I-A2 falsifier: tenant-scoped audit export never carries another
  # tenant's events. Tenant exports exist on the shipped server only
  # under the KISEKI_AUDIT_CROSS_TENANT_READ opt-in, so this runs on a
  # dedicated cluster started with it. The isolating decision is the
  # per-tenant shard selection in `AuditLog::query`. The tenant-scoped event
  # is the record a cross-tenant read writes into the read tenant's shard.
  # Before 2026-12-19 it was the record of `POST /admin/keys/shred`, which
  # claimed a crypto-shred that destroyed nothing (D26a-iii).
  @integration @multi-node @lemma:I-A2
  Scenario: A tenant's audit export holds no other tenant's events (I-A2)
    Given a 3-node kiseki cluster with cross-tenant audit reads enabled
    When the cluster admin reads the audit export for tenant 00000000-0000-0000-0000-0000000000a1 on node-1
    Then the audit export for tenant 00000000-0000-0000-0000-0000000000b2 on node-1 holds no event of tenant 00000000-0000-0000-0000-0000000000a1
    And the audit export for tenant 00000000-0000-0000-0000-0000000000a1 on node-1 holds the record of that read

  # --- Cluster-admin break-glass access grants (I-T1) ---
  # A full set of step definitions for these three scenarios has existed in
  # `steps/control.rs` since the IAM work landed, bound to no scenario at
  # all -- so `AccessRequest`'s approve/deny lifecycle and the `can_access`
  # tenant-isolation gate were never exercised by the suite. The steps are
  # homed here. `can_access` is the gate (I-T1); `grant_window_open` is
  # deliberately not, and asserting it alone is what let a grant that
  # ignored the tenant comparison look correct.

  @library
  Scenario: A pending cluster-admin access request grants nothing (I-T1)
    Given cluster admin "ops-alice" needs to diagnose an issue with "org-pharma" data
    When "ops-alice" submits an access request for "org-pharma" config/logs
    Then the request is queued for tenant admin "pharma-admin" approval
    And "ops-alice" cannot access tenant data until approved

  @library
  Scenario: An approved access grant reaches only the granting tenant (I-T1)
    Given cluster admin "ops-alice" needs to diagnose an issue with "org-pharma" data
    And "pharma-admin" approves "ops-alice" access request
    When the approval is processed with:
    Then "ops-alice" can read tenant config/logs for "trials" namespace only
    And access expires after 4 hours automatically

  @library
  Scenario: A denied access request grants nothing (I-T1)
    Given cluster admin "ops-alice" needs to diagnose an issue with "org-pharma" data
    And "pharma-admin" denies "ops-alice" access request
    Then "ops-alice" cannot access any "org-pharma" tenant data

  # ADR-009 (2026-12-28), I-NG7: one record for each request at whichever edge, with who
  # it was, for the tenant's admin only. Each request of the scenario has a size of its own, which is how
  # its record is found. Mutants: I-NG7, I-NG7-*.
  @integration @s3 @native @lemma:I-NG7
  Scenario: Whatever is done with a tenant's data is on record once, over every protocol (I-NG7)
    Given a 3-node mTLS kiseki cluster of its own
    When the identity provider of the tenant that NFS serves vouches for people who may add files
    And the tenant's admin has reads recorded
    And Alice stores and reads what is hers over every protocol at every node, and Bob is refused
    Then within 60 seconds the tenant's admin finds each of these on record once, with who it was
    And the admin of another tenant finds none of them

  # What a client was told is on record, whatever happens to the node that told it. Only a node
  # that is killed may lose the last second or so, and the audit log says when that was.
  @integration @s3 @lemma:I-NG7
  Scenario: No answer goes without a record while servers stop, are cut off and are killed (I-NG7)
    Given a 3-node mTLS kiseki cluster of its own
    When anyone of the tenant that NFS serves may do everything
    And the tenant's admin has reads recorded
    And clients store and read at every node, and node-2 is told to stop meanwhile
    And clients store and read at every node, and node-1 hears nothing from the others for a while
    And clients store and read at every node, and node-3 is killed meanwhile
    Then within 60 seconds every answer is on record once, or the node that was killed has a gap there

  # ADR-009 (2026-12-28), I-A8. A segment is removed as a whole, the oldest first, and only when
  # nobody holds it. This is for want of room: the least age is a day, so that part is in tests
  # of the ledger only. No retention hold on data covers the segments, so their bytes go too
  # (ADR-009 §4, ADR-051). The log's own events leave after 90 days at least, so here is only that
  # they begin to age (§8). Mutants: I-A8, I-C2b-holds-keep-segments, I-A8-events-never-age.
  @integration @s3 @lemma:I-A8
  Scenario: Records of operations leave the audit log when they may, and it says up to when (I-A8)
    Given a 3-node mTLS kiseki cluster of its own with small disks
    When anyone of the tenant that NFS serves may do everything
    And a cluster admin limits the records of operations to 0.1 percent of a node
    And the tenant's admin holds the tenant's records
    And a cluster admin sets a retention hold on the data of a namespace
    And clients store more at every node than there is room for records
    Then none of the tenant's records has left when it is time
    And the audit log has set the time from which its own events grow old
    When the tenant's admin lifts the hold
    Then the oldest records leave at every node, and the audit log says up to when
    And the disks get that room back, for no retention hold covers the audit log

  # ADR-009 §7 (2026-12-29). No hold here: only the receiver keeps them. Mutant: I-A8-nobody-has-a-receiver.
  @integration @s3 @lemma:I-A8
  Scenario: Records of operations leave the audit log only after the tenant's receiver has them (I-A8)
    Given a 3-node mTLS kiseki cluster of its own with small disks
    When anyone of the tenant that NFS serves may do everything
    And a cluster admin limits the records of operations to 0.1 percent of a node
    And the tenant's admin turns the pipeline of the records on
    And clients store more at every node than there is room for records
    Then none of the tenant's records has left when it is time
    When the tenant's receiver fetches what there is
    Then the oldest records leave at every node, and the audit log says up to when
    And the receiver has a record of every write, once
    And the receiver has the tenant's own events too, once

  # ADR-009 §7 (owner, 2027-01-01, G75). A tenant that is gone cannot turn its pipeline off.
  # Mutant: I-T4-a-tenant-is-gone-when-it-is-not.
  @integration
  Scenario: A cluster admin ends the pipeline of a tenant whose key is destroyed, and no other (I-T4, I-A8)
    Given a 3-node mTLS kiseki cluster with cross-tenant audit reads enabled
    When the admin of a tenant without data turns the pipeline of its records on
    Then no cluster admin turns that pipeline off
    When that tenant's keys are shredded at the cluster's keyserver
    Then a cluster admin turns the pipeline off, and the tenant's trail says who

  # ADR-009 §4 (2026-12-29), the ceiling. Nothing that is held is removed for it, so new
  # records have to stay out. Mutant: I-A8-nobody-is-told.
  @integration @s3 @lemma:I-A8
  Scenario: Records of operations take no more than a tenth of a disk, and the audit log says when they are missing (I-A8)
    Given a 3-node mTLS kiseki cluster of its own with tiny disks
    When anyone of the tenant that NFS serves may do everything
    And the tenant's admin holds the tenant's records
    And clients store and read at every node, also when there is no room for more records
    Then the records take no more room once they have a tenth of a disk
    And clients went on, and every write is on record or in a time of which the audit log says that records are missing
