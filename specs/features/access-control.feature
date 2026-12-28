@deferred-feature
Feature: Access control inside a tenant
  Identities come from the tenant's own provider. A rights list on each object
  and directory says who may do what, a policy of the namespace can narrow it,
  and every protocol asks the same decision (`theorem.md` clause (Z), family
  I-Acc).

  Written before the code (GH #117), as the rules that it was to meet. It is
  built (ADR-059), and what runs on a cluster is in `authentication.feature`.
  The scenarios here stay deferred: they say what was meant, and no step runs
  them. Where they and ADR-059 differ, the ADR is right. Two things came out
  otherwise. An S3 key that has run out is told 400 "ExpiredToken", as AWS does.
  And in a bucket that does not let somebody in, they are refused, not told
  that there is no such object: that a bucket exists is no secret in its tenant.
  Where the rules are tested:

  - who asks: `cluster_control/sessions/tests.rs`, `s3_identity.rs`,
    `nfs_passes.rs`; on a cluster "Whoever shows a token is who it says";
  - reads: `rights_read.rs`, `rights_posix.rs`, `several_shards.rs`, and
    `nfs4_locks.rs` for an open file; on a cluster every scenario of I-Acc2;
  - changes: `rights_write.rs`, `rights_change.rs`, and `s3_policy.rs` for a
    slow body; on a cluster every scenario of I-Acc3;
  - the decision: `kiseki-common/src/rights/tests.rs`, `policy_text/tests.rs`;
    on a cluster the two of I-Acc4;
  - the list and its views: `rights_made.rs`, `rights_files.rs`,
    `rights_nfs.rs`, `rights_change.rs`; on a cluster the one of I-Acc7;
  - the tenant's admin: `judge/tests.rs`, and for the record of a change
    `kiseki-control/src/grpc/rights/tests.rs`; on a cluster "An object is
    reached by its name".

  Background:
    Given a 3-node mTLS kiseki cluster
    And tenant "org-pharma" with an identity provider that vouches for "alice" in group "genomics" and for "bob" in no group
    And bucket "trials" whose list lets group "genomics" add and list, and lets everybody through

  # --- who asks (I-Acc1) ---

  @lemma:I-Acc1
  Scenario: A token that has expired is nobody's
    Given "alice" exchanged a token for an S3 key that expires in 60 seconds
    When 61 seconds have passed and "alice" reads "trials/run-1" with that key
    Then the answer is 403 "ExpiredToken"
    And no byte of "trials/run-1" was sent

  @lemma:I-Acc1
  Scenario: A provider speaks for its own tenant only
    Given tenant "org-biotech" with an identity provider that vouches for "alice" too
    When the "alice" of "org-biotech" reads "trials/run-1" of "org-pharma"
    Then she is told that there is no such bucket

  @lemma:I-Acc1
  Scenario: What a client says of itself is no identity
    Given "alice" wrote "trials/run-1"
    When an NFS client with the certificate of "org-pharma" and AUTH_SYS uid 0 reads "/trials/run-1"
    Then it is told that there is no such file

  # --- reads (I-Acc2, I-Acc5) ---

  @lemma:I-Acc2 @lemma:I-Acc5
  Scenario Outline: What one identity wrote is not there for another
    Given "alice" wrote "trials/run-1" with "dose 40 mg"
    When "bob" reads "trials/run-1" over <protocol>
    Then he gets exactly the answer that he gets for "trials/none"
    When "alice" reads "trials/run-1" over <protocol>
    Then she gets "dose 40 mg"

    Examples:
      | protocol |
      | S3       |
      | NFS      |
      | FUSE     |
      | native   |

  @lemma:I-Acc2
  Scenario: A directory that is closed closes what is in it
    Given "alice" wrote "trials/closed/run-2" and lets everybody read it
    And the list of "trials/closed" lets only "alice" through
    And "trials/closed" and "trials/closed/run-2" are in different shards
    When "bob" reads "trials/closed/run-2" over S3
    Then he is told that there is no such object

  @lemma:I-Acc2
  Scenario: An open file is no way around a right that was withdrawn
    Given "bob" may read "trials/run-1" and has it open over NFS
    When "alice" takes that right away and the change is acknowledged
    Then the next read of "bob" on the open file is refused

  # --- changes (I-Acc3) ---

  @lemma:I-Acc3
  Scenario Outline: A change needs its right
    Given "alice" wrote "trials/run-1" and lets "bob" read it
    When "bob" asks over <protocol> to <change> "trials/run-1"
    Then he is refused
    And "trials/run-1" has the content and the list that "alice" gave it

    Examples:
      | protocol | change            |
      | S3       | overwrite         |
      | S3       | delete            |
      | NFS      | append to         |
      | NFS      | rename            |
      | FUSE     | change the mode of |

  @lemma:I-Acc3
  Scenario: A right withdrawn on one node holds on the next request to another
    Given "bob" may write "trials/run-1"
    When "alice" takes that right away through node 1 and the change is acknowledged
    And "bob" overwrites "trials/run-1" through node 2
    Then he is refused

  @lemma:I-Acc3
  Scenario: A right withdrawn while a body is on its way counts
    Given "bob" may write "trials/run-1"
    And "bob" has started to overwrite "trials/run-1" over S3 and sends its body slowly
    When "alice" takes that right away and the change is acknowledged
    And the rest of the body arrives
    Then he is refused

  @lemma:I-Acc3
  Scenario Outline: Making a directory of a prefix that others use needs their owner's right
    Given "alice" stored "trials/a/x" over S3 and nobody made a directory "trials/a"
    And "bob" may add to "trials"
    When "bob" <does it> over NFS
    Then he is refused
    And "alice" reads "trials/a/x" over S3

    Examples:
      | does it                                        |
      | makes a directory "trials/a"                   |
      | renames his empty directory "trials/d" to "trials/a" |

  @lemma:I-Acc2
  Scenario Outline: A version that was replaced is gone, whoever knows its id
    Given "bob" may read "trials/run-1" and knows its id
    When "alice" overwrites "trials/run-1" and takes that right away
    Then "bob" asks for that id over <protocol> and is told that there is no such object

    Examples:
      | protocol   |
      | S3         |
      | native API |
      | NFS        |

  @lemma:I-Acc2
  Scenario: What is written into a closed directory is not shown by the rights from before
    Given "bob" may read "trials/d/x"
    When "alice" sets the mode of the directory "trials/d" to 0700
    And "alice" then overwrites "trials/d/x"
    Then no read of "bob" over S3 on any node shows the new content

  @lemma:I-Acc5
  Scenario: Whoever may read an object is not told that it is gone
    Given "bob" may read "trials/run-1" and may not list "trials"
    When "bob" deletes "trials/run-1" over S3
    Then he is refused and told that he lacks the right
    And "bob" reads "trials/run-1" over S3

  # --- the decision (I-Acc4) ---

  @lemma:I-Acc4
  Scenario: The first entry that fits decides
    Given the list of "trials/run-1" denies "bob" reading and then allows everybody to read
    When "bob" reads "trials/run-1" over S3
    Then he is refused

  @lemma:I-Acc4
  Scenario: "Everybody" is every identity
    Given the list of "trials/run-1" allows everybody to read
    When a request signed with a long-lived access key of "org-pharma" reads "trials/run-1"
    Then it is told that there is no such object

  @lemma:I-Acc4
  Scenario Outline: A policy narrows over every protocol and never widens
    Given bucket "trials" with a policy that allows only reading
    And "alice" may write "trials/run-1" by its list
    And "bob" may not read "trials/run-1" by its list
    When "alice" overwrites "trials/run-1" over <protocol>
    Then she is refused
    When "bob" reads "trials/run-1" over <protocol>
    Then he is told that there is no such object

    Examples:
      | protocol |
      | S3       |
      | NFS      |
      | FUSE     |

  @lemma:I-Acc4
  Scenario: A policy that cannot be judged everywhere is refused when it is stored
    When the tenant's admin stores a policy for "trials" with the condition "aws:Referer"
    Then the answer is 400 and names "aws:Referer"
    And "trials" has the policy that it had before

  # --- the list stays with the object (I-Acc7) ---

  @lemma:I-Acc7
  Scenario: An overwrite does not undo a change of rights
    Given "alice" wrote "trials/run-1" and lets "bob" read it
    And an overwrite of "trials/run-1" was acknowledged and is not in the log yet
    When "alice" takes the right of "bob" away
    And the overwrite reaches the log
    Then "bob" may not read "trials/run-1"

  @lemma:I-Acc7
  Scenario: The mode shows what the list gives
    Given "alice" wrote "trials/run-1" and lets "bob" read it
    When "alice" sets the mode of "trials/run-1" to 0600 over NFS
    Then "bob" may not read "trials/run-1" over S3

  # --- the tenant's admin (I-Acc10) ---

  Scenario: The tenant's admin manages rights and does not read
    Given "alice" wrote "trials/run-1"
    When the tenant's admin reads "trials/run-1"
    Then they are refused
    When the tenant's admin lets themselves read "trials/run-1"
    Then the audit log of "org-pharma" has that change with the admin's identity
    And the tenant's admin reads "trials/run-1"
