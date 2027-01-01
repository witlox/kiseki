Feature: A tenant's own key at its key provider (ADR-028, "As built")

  A tenant may keep a key of its own in a HashiCorp Vault (or an OpenBao,
  which answers alike). Without it nobody reads the tenant's data from the
  disks of the cluster, its operator included. What it does not protect from
  is in docs/admin/key-management.md. Other providers are not built: see the
  last scenarios.

  The servers, the keyserver and `kiseki-admin` are the real ones. The Vault
  is a stand-in that answers as the documentation says and counts what it is
  asked; `tests/vault/run.sh` has the same client ask a real Vault.

  # Mutants: verification/mutants/I-K16-*.patch.
  @integration @multi-node
  Scenario: When a tenant destroys its own key, no node opens its data any more (I-K16, I-K5)
    Given a 3-node mTLS kiseki cluster of its own that may ask a Vault, and two tenants
    When a cluster admin marks one tenant as one that brings its own key
    Then nothing can be stored for that tenant yet, and the other tenant is served
    And the key is not put into force with one node that is named twice
    When the tenant's admin puts the key in its Vault into force with kiseki-admin
    Then every node stores and serves that tenant's objects, and says that it opened the key
    When the tenant's admin changes to another key in the Vault, and destroys the first
    Then every node reads what was stored before, and stores more
    When the tenant destroys its key in the Vault
    Then within 30 seconds no node reads or stores anything of that tenant, and it is never said to be missing
    And the other tenant is still served

  # The proven function `circuit_breaker_allows_request` decides when a node
  # may ask again. Always yes: a Vault in trouble gets every request of every
  # client. Always no: the tenant is never served again.
  @integration @multi-node
  Scenario: A Vault in trouble is left alone, and the tenant is served again when it has recovered (I-K16)
    Given a 3-node mTLS kiseki cluster of its own that may ask a Vault, and two tenants
    When a cluster admin marks one tenant as one that brings its own key
    And the tenant's admin puts the key in its Vault into force with kiseki-admin
    Then every node stores and serves that tenant's objects, and says that it opened the key
    When the Vault takes questions and answers none
    Then each request of that tenant ends within 10 seconds, and the other tenant waits for nothing
    When the Vault answers every question with an error
    Then while clients ask every node for 70 seconds, each asks the Vault 8 times at most
    And the other tenant is still served
    When the Vault answers again
    Then within 60 seconds every node serves that tenant again

  # Not built (ADR-028, "Not built").
  @deferred-feature
  Scenario: A tenant keeps its own key in a KMIP 2.1 server
    Given a tenant that brings its own key, and a KMIP 2.1 server that has it
    When the tenant's admin puts that key into force
    Then every node stores and serves that tenant's objects

  @deferred-feature
  Scenario: A tenant keeps its own key in AWS KMS
    Given a tenant that brings its own key, and an AWS KMS that has it
    When the tenant's admin puts that key into force
    Then every node stores and serves that tenant's objects

  @deferred-feature
  Scenario: A tenant keeps its own key in a PKCS#11 device
    Given a tenant that brings its own key, and a PKCS#11 device that has it
    When the tenant's admin puts that key into force
    Then every node stores and serves that tenant's objects

  @deferred-feature
  Scenario: A tenant with data under the cluster's keys takes a key of its own
    Given a tenant that has objects under the keys of the cluster
    When the tenant's admin puts a key of its own into force
    Then every object is sealed again, and the keys of the cluster open none of them
