# Monitoring and Alerts

What to watch, and what to be woken for. Every storage node offers its metrics in the format of Prometheus. **Keyservers offer none**: watch their process and
their log.

## Collect the metrics

```yaml
# prometheus.yml
scrape_configs:
  - job_name: kiseki
    scrape_interval: 15s
    static_configs:
      - targets: ['node1.example.com:9090', 'node2.example.com:9090', 'node3.example.com:9090']
```

`http://<node>:9090/metrics` needs no token and is not encrypted. Some values have the ids of tenants in them. So let only the monitoring and the nodes reach this port.

`http://<node>:9090/health` answers `OK` once the node has its key, and 503 before. Load balancers can use it. It says nothing about shards.

## Alerts

Take these as a beginning. Most need an answer today; those with `severity: critical` need one now.

```yaml
groups:
  - name: kiseki
    rules:
      - alert: KisekiNodeDown
        expr: up{job="kiseki"} == 0
        for: 2m
        labels: {severity: critical}

      - alert: KisekiNoKey                  # the node serves nothing
        expr: kiseki_master_key_epoch == 0
        for: 2m
        labels: {severity: critical}

      - alert: KisekiKeysInMemoryExposed    # somebody may have read keys
        expr: max by (instance, sign) (kiseki_memory_exposed) > 0
        labels: {severity: critical}

      - alert: KisekiQuorumLost             # writes that did not reach enough nodes
        expr: increase(kiseki_fabric_quorum_lost_total[5m]) > 0
        labels: {severity: critical}

      - alert: KisekiMetadataStopped        # a node no longer follows a shard
        expr: kiseki_composition_hydrator_stalled == 1
        for: 5m
        labels: {severity: critical}

      - alert: KisekiMetadataStoreErrors    # disk full, or broken
        expr: increase(kiseki_composition_store_commit_errors_total[5m]) > 0
        labels: {severity: critical}

      - alert: KisekiDataDirectoryFull
        expr: >
          kiseki_node_metadata_capacity_bytes{kind="used"}
            > ignoring(kind) kiseki_node_metadata_capacity_bytes{kind="soft_limit"}
        for: 10m
        labels: {severity: warning}

      - alert: KisekiDataDisksFull          # nothing stops writes before 100 %
        expr: kiseki_storage_device_used_bytes / kiseki_storage_device_total_bytes > 0.75
        for: 10m
        labels: {severity: warning}

      - alert: KisekiMemberBehind
        expr: kiseki_log_member_behind_deltas > 0
        for: 30m
        labels: {severity: warning}

      - alert: KisekiClock
        expr: kiseki_clock_unsync == 1 or max by (instance) (kiseki_clock_skew_seconds) > 0.5
        for: 2m
        labels: {severity: warning}

      - alert: KisekiSplitStuck
        expr: kiseki_shard_splits_stuck > 0
        for: 10m
        labels: {severity: warning}

      - alert: KisekiMaintenanceForgotten
        expr: kiseki_cluster_maintenance == 1 or kiseki_shards_in_maintenance > 0
        for: 4h
        labels: {severity: warning}

      - alert: KisekiOperationsNotRecorded  # refused, because the audit log is away
        expr: increase(kiseki_audit_operations_refused_total[10m]) > 0 or kiseki_audit_records_no_room == 1
        labels: {severity: warning}

      - alert: KisekiTenantKeyProvider      # a tenant's own key does not come
        expr: kiseki_own_key_failing_seconds > 600
        labels: {severity: warning}
```

Kiseki does not watch everything. Watch with other tools:

| What | Why |
|---|---|
| Free space on **every** mount that `KISEKI_DEVICE_TAGS` names | The limits of Kiseki look at the data directory only |
| The keyservers: process, disk, and `this member has no vote` in the log | They have no metrics. Without them nodes that start get no key |
| The end dates of all [certificates](../install/certificates.md#renew-a-certificate) | Nothing reminds you, and then connections fail |
| SMART values, and the state of each RAID | Nothing reads them |

## Metrics

A node has its own values: add up, or take the largest, over all nodes. Where it says "leads" only the node that leads has a value.

### Requests

| Metric | What |
|---|---|
| `kiseki_gateway_requests_total{method,status}`, `kiseki_gateway_request_duration_seconds{method}` | S3 requests, and how long they took. NFS and mounts are not counted |
| `kiseki_gateway_put_phase_duration_seconds`, `kiseki_gateway_get_phase_duration_seconds` | The steps of a write and a read |
| `kiseki_gateway_read_retry_exhausted_total` | Reads that gave up waiting for this node to catch up |
| `kiseki_chunk_write_bytes_total`, `kiseki_chunk_read_bytes_total` | Bytes written and read |
| `kiseki_quota_refused_total{what}` | Requests refused because of a [quota](maintenance-and-limits.md#quotas): `capacity`, `data-ops`, `metadata-ops` |
| `kiseki_native_tokens_refused_total` | Tokens that did not hold. The log has the reason |
| `kiseki_native_stream_cap_rejected_total` | Writes of the native API refused because a tenant had too many at once |
| `kiseki_native_lease_renewals_total` | Leases on files that were renewed |
| `kiseki_native_topology_stale_leader_redirects_total{protocol,tenant}` | Requests sent on to another node |

### Space

| Metric | What |
|---|---|
| `kiseki_storage_device_used_bytes`, `…_total_bytes` | The data disks of this node together |
| `kiseki_pool_device_capacity_bytes{pool,device_id,kind}` | Each of them: `total`, `used`, `free` |
| `kiseki_storage_tier_{fast,bulk,cold}_{used,total}_bytes` | By kind: NVMe, SSD, HDD |
| `kiseki_storage_logical_bytes`, `kiseki_storage_physical_bytes` | What clients wrote, and what it takes |
| `kiseki_storage_meta_bytes`, `kiseki_storage_small_bytes` | Metadata, and small files |
| `kiseki_node_metadata_capacity_bytes{kind}` | The file system of the data directory: `total`, `used`, `soft_limit`, `hard_limit` |
| `kiseki_shard_inline_threshold_reason{reason}` | Shards that this node leads, by why small files are kept with the names or not. `hard_limit` above 0: a node's disk is nearly full |
| `kiseki_node_shared_disk{store}` | 1: metadata or small files are on the [disk of the system](../install/planning.md#disks-of-a-storage-node) |
| `kiseki_replaced_objects_waiting` | Objects that were replaced and have not left yet. If it does not fall, look for a retention hold |
| `kiseki_orphan_chunks_freed_total`, `kiseki_small_objects_freed_total`, `kiseki_replaced_objects_removed_total` | What was freed |

### Shards and nodes

| Metric | What |
|---|---|
| `kiseki_fabric_peers_up` | How many other nodes answered last |
| `kiseki_fabric_quorum_lost_total` | Writes that did not reach enough nodes |
| `kiseki_log_member_behind_deltas{shard,member}` | A node that lacks a lot of a shard's log. Seen by who leads |
| `kiseki_log_prune_member_left_out_total` | The log was cut without waiting for a node that is away. Drain it, or bring it back |
| `kiseki_log_intent_backlog` | Confirmed writes that are not in the log yet. If it grows, more is written than a shard can take |
| `kiseki_composition_hydrator_stalled` | 1: this node no longer follows one of its shards |
| `kiseki_shards_not_split`, `kiseki_shards_not_merged`, `kiseki_shards_on_slow_disks`, each `{reason}` | [What holds the cluster back](shards.md#splits-that-begin-by-themselves) |
| `kiseki_shard_splits_by_itself_total`, `kiseki_shard_merges_by_itself_total`, `kiseki_shard_votes_moved_total` | What it has done by itself |
| `kiseki_shard_splits_stuck`, `kiseki_merged_shards_open` | What is not finished |
| `kiseki_cluster_maintenance`, `kiseki_shards_in_maintenance` | [Maintenance](maintenance-and-limits.md#maintenance-mode) |
| `kiseki_clock_skew_seconds{peer}`, `kiseki_clock_unsync` | Clocks. From 0.5 s on the node warns. From 5 s on nodes refuse each other's tokens, and from 20 s on writes too |
| `kiseki_raft_log_barrier_duration_seconds` | How long the disk of the logs takes to sync |
| `kiseki_raft_transport_connection_cap_exceeded_total` | Connections from another node that were refused: `KISEKI_RAFT_PER_PEER_MAX` |

### Keys

| Metric | What |
|---|---|
| `kiseki_master_key_epoch`, `kiseki_master_key_epochs_held` | The system key, and how many older ones the node still has. Alike on all nodes; 0 is no key |
| `kiseki_memory_exposed{sign}` | 1: somebody may get at the keys in memory. See [Keys](../secure/keys.md#how-keys-are-protected-in-memory) |
| `kiseki_own_key_failing_seconds`, `kiseki_own_key_questions_total{outcome}` | [Tenants' own keys](../secure/tenants-own-key.md). While the first is not 0, no small files are freed, of any tenant |
| `kiseki_chunks_under_retiring_keys`, `kiseki_logs_with_retiring_keys`, `kiseki_small_objects_under_retiring_keys` | While [old keys are retired](../secure/keys.md#retiring-old-epochs): what is still under them |
| `kiseki_identity_provider_fetch_failures_total`, `kiseki_identity_provider_keys_age_seconds{tenant}` | Signing keys of identity providers |

### Audit log

| Metric | What |
|---|---|
| `kiseki_audit_operations_refused_total` | Operations refused because they could not be recorded |
| `kiseki_audit_records_taken_timestamp_seconds` | When the audit log last took this node's records |
| `kiseki_audit_spool_bytes`, `kiseki_audit_spool_max_bytes` | Records that wait on this node's disk, and how much they may take |
| `kiseki_audit_records_device_permille` | What records take of the fullest data disk, in thousandths. The audit log stops at 90 |
| `kiseki_audit_records_no_room`, `kiseki_audit_records_tenants_without_room` | Records are missing for want of room |
| `kiseki_audit_pipeline_oldest_timestamp_seconds` | The oldest record that a tenant's receiver has not confirmed |

### Sealed link

`kiseki_native_sealed_link_refused_total{reason}`, `kiseki_native_cxi_attestation_throttled_total{reason}`, `kiseki_native_cxi_verify_queue_depth` and `kiseki_native_cxi_verify_duration_seconds`, if you use the [sealed link](../reference/settings.md#sealed-link).

### Metrics that say nothing

These are there, and nothing counts them: they stay at 0 or are missing. Do not build on them.

`kiseki_raft_commit_latency_seconds`, `kiseki_raft_entries_total`, `kiseki_chunk_ec_encode_seconds`, `kiseki_pool_capacity_total_bytes`, `kiseki_pool_capacity_used_bytes`,
`kiseki_pool_device_errors_total`, `kiseki_transport_connections_active`, `kiseki_transport_connections_idle`, `kiseki_shard_delta_count`, `kiseki_compactor_backlog_seconds`,
`kiseki_key_rotation_total`, `kiseki_crypto_shred_total`

So "Raft" and "Connections" in `kiseki-admin status` are always 0.

## Without Prometheus

```bash
kiseki-admin status
kiseki-admin nodes
kiseki-admin history --hours 3      # kept in memory for 3 hours, every 10 seconds
kiseki-admin events                 # a node stopped to answer, or is well again
```

The [web page](dashboard.md) shows much of this too, and has more on disks, quotas and holds.

## Logs

Plain text on the standard output, so `journalctl -u kiseki-server`. [`RUST_LOG`](../reference/settings.md#logs-traces-metrics) says how much: `info` by default, and for one part more with `info,kiseki_raft=debug`.

Names of files, content and keys are not meant to be in a log; ids of tenants and buckets are.

Who did what is not in the log but in the [audit records](../secure/audit.md).

## Traces

With `OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4317` a node sends a trace of each request to a collector that speaks OTLP over gRPC, such as Jaeger. `OTEL_TRACES_SAMPLER_ARG=0.01` sends one of a hundred: use that in production. The connection to the collector is not encrypted unless you see to it.
