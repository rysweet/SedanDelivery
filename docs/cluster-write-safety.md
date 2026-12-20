---
layout: default
title: Cluster Write Safety
---

# Cluster Write Safety

Why SedanDelivery's Redis Cluster path is safe after `#745`, what changed, and
what residual risks still remain.

## Contents

- [The Problem: Cluster-Unsafe Pipelines and Metadata Reads](#the-problem-cluster-unsafe-pipelines-and-metadata-reads)
- [The Fix](#the-fix)
- [What Keeps Writes Correct](#what-keeps-writes-correct)
- [Guarded Commits](#guarded-commits)
- [Registry Validation (SCARD Batching)](#registry-validation-scard-batching)
- [Pipeline Slot Guard](#pipeline-slot-guard)
- [Residual Risk](#residual-risk)
- [The Write Lock](#the-write-lock)
- [Write-Lock Observability](#write-lock-observability)
- [Delete Size Guard](#delete-size-guard)
- [Runbook: Clearing a Stuck `_deleting` Marker](#runbook-clearing-a-stuck-_deleting-marker)
- [Verification](#verification)

> **See also**: the [Cluster Consistency Contract](cluster-consistency-contract)
> is the canonical user-facing statement of what these mechanisms guarantee.

---

## The Problem: Cluster-Unsafe Pipelines and Metadata Reads

Issue `#745` was not just a `MULTI/EXEC` problem. Two different cluster-unsafe
behaviours were present:

1. **Generic pipeline execution on cluster connections**

   `redis-rs` 1.0.4 does not let a `ClusterConnection` execute a normal
   `redis::Pipeline::query()` call. In cluster mode, slot-local batches must be
   dispatched through `redis::cluster::cluster_pipe()`.

2. **Planner and DDL paths still used keyspace `SCAN`**

   Bolt queries eventually call metadata helpers such as `graph_stats` and
   `all_label_names`. Those helpers, plus `DROP INDEX` and `DELETE GRAPH`,
   previously depended on keyspace `SCAN`. In Redis Cluster, keyspace `SCAN`
   does not carry a reliable slot hint, so the command may be routed to the
   wrong shard or rejected.

The externally visible symptom was the real Bolt error:

```text
This command cannot be safely routed in cluster mode - Client
```

That is why the first narrow fix ("remove `.atomic()`") was not sufficient on
its own: store-level writes improved, but the real planner/Bolt path still
failed until the metadata and cleanup paths were made cluster-safe too.

---

## The Fix

`#745` landed three complementary changes:

### 1. Cluster-aware pipeline dispatch

`sd2-redis-store/src/connection.rs` now exposes a `RedisPipeline` wrapper via
`RedisConn::pipeline()`.

- Standalone mode executes through `redis::pipe()`
- Cluster mode executes through `redis::cluster::cluster_pipe()`

This keeps batching fast without pretending generic pipeline execution works on
cluster connections.

### 2. Preserve the concrete connection type until execution

The write/read/index call sites now keep a concrete `RedisConn` alive until the
pipeline is actually executed. That matters because the final dispatch decision
depends on whether the connection is standalone or cluster-backed.

### 3. Replace cluster-unsafe `SCAN` metadata paths with registries and cleanup manifests

Per-graph registries are now maintained alongside the existing label and
relationship-type sets:

- `G:{g}:_labels`
- `G:{g}:_reltypes`
- `G:{g}:_propidx`

These registries let SedanDelivery enumerate graph metadata and reconstruct
cleanup/index keys without global keyspace scans.

The affected paths now use registries plus entity-set fallback instead of
cluster-unsafe `SCAN`:

- `all_label_names`
- `graph_stats`
- `drop_index`
- `delete_graph`

`G:{g}:_propidx` is a cleanup manifest rather than planner metadata. It lets
`delete_graph` remove propidx sets even if non-atomic index creation or indexed
writes fail after the propidx key was created but before index metadata was
fully registered.

See [Redis Key Schema](redis-key-schema) for the full key contract.

---

## What Keeps Writes Correct

Three properties together make the cluster write path correct:

### 1. Hash-tag slot affinity

Every per-graph key uses the form `G:{g}:...`. Redis Cluster hashes only the
content inside `{...}`, so all keys for graph `g` land on the same slot.

That means a per-graph batch does **not** fan out across shards.

### 2. Guarded commits instead of a graph write lock

Node and edge writes take no lock. Each write reads what it needs, computes
its changes, and sends them as one Lua script, a *guarded commit*. The script
first checks that the state the changes were computed from is unchanged, and
only then applies every change. If a check fails, nothing is written, and the
write reads again and computes a fresh commit. Writers on one graph therefore
neither wait for each other nor fail because another writer was busy; two
writers that change the same node take turns. See
[Guarded Commits](#guarded-commits).

Only graph-level operations take the per-graph lock `G:{g}:write_lock`:
`create_graph`, `delete_graph`, `create_index`, `drop_index`, metadata repair
and `finalize_delete`. See [The Write Lock](#the-write-lock).

`delete_graph` also uses a temporary marker:

```text
G:{g}:_deleting
```

While `_deleting` exists, reads treat the graph as already gone and
`create_graph(g)` is rejected, but `delete_graph(g)` itself can be retried. That
closes the old hole where cleanup could fail after the graph name was already
released for reuse.

### 3. Registries are validated against backing sets

`G:{g}:_labels` and `G:{g}:_reltypes` are membership registries, not blind
truth. Readers validate registry members by checking the corresponding backing
set cardinality (`SCARD G:{g}:label:{label}` / `SCARD G:{g}:reltype:{type}`).

That means a stale registry entry does not become a false visible label or
relationship type in query planning.

---

## Guarded Commits

Every node and edge write is one guarded commit: a list of *guards* and a list
of *changes*, sent to `GUARDED_COMMIT_SCRIPT` in
`sd2-redis-store/src/writes/commit.rs`.

| Guard | Holds when |
|---|---|
| `F key field value` | field `field` of hash `key` equals `value` (or is absent) |
| `V key value` | string `key` equals `value` (or is absent) |
| `E key 1\|0` | `key` exists (or does not) |
| `S key members...` | set `key` holds exactly these members |

The changes are `HSET`, `SADD`, `SREM`, `DEL`, `INCR` and `FLOOR` (raise a
sequence counter to at least a value). The script checks every guard, then
checks that every change is well formed, and applies the changes only when
both hold. Lua scripts run without interleaving on their slot, and every key
of a commit carries the graph's `{g}` hash tag, so a commit is atomic in
standalone and cluster mode alike. A reader never sees a node without its
label sets, or an edge without both adjacency entries.

What each write guards:

| Write | Guards |
|---|---|
| Every node and edge write | the graph's fence counter `G:{g}:write_lock_fence` still holds the value read before the graph's existence was checked, and `G:{g}:_deleting` is absent |
| Every node write | the sets of indexes in use (`G:{g}:indexes`) and being built (`G:{g}:indexes_building`) are the ones read, so no property-index entry is missed |
| Create node or edge | the new node or edge key is absent; for an edge, both end nodes exist |
| Set or remove properties, add or remove labels | the node's `labels` and `props` fields (or the edge's `props`) are the ones read |
| Delete node | the node's `labels` and `props` and its adjacency sets are the ones read; `DETACH DELETE` removes those edges in the same commit |
| Delete edge | the edge exists |
| Batch create | one commit per chunk of `GQL_REDIS_BATCH_PIPELINE_CHUNK_SIZE` items, with the same guards for each item: each reserved node or edge key is still absent, since another writer can put an entity with an injected `_sd2_id` or `_sd2_eid` there between the reservation and the commit |

When a guard fails, the write reads again and builds a new commit after a
random pause of at most 20 ms. When what it reads shows that the write can no
longer succeed (the graph or a node is gone, or an ID is taken), it fails with
`GraphNotFound`, `NodeNotFound` or `ConstraintViolation` instead. A write
whose guards keep failing for 30 s fails with `TransactionConflict`.

### The fence counter

`G:{g}:write_lock_fence` moves on whenever a graph-level operation takes the
graph lock, and again in the same step in which `delete_graph` or
`finalize_delete` clears the `_deleting` marker (after the graph name has left
the registry). A write reads the counter, then checks that the graph exists,
and guards the value it read. A write that checked the graph before a delete
finished can therefore not land after it, and a write that checks afterwards
finds the graph gone: no write lands in a deleted graph. Automatic IDs are
reserved by `GUARDED_INCRBY_SCRIPT` under the same two guards, so a racing
writer cannot bring back the sequence counter of a deleted graph either.

The counter is no longer threaded through a lease, and the store no longer
returns `StorageError::LockFenced`.

### Index builds alongside writes

`create_index` first adds the new index to `G:{g}:indexes_building`; from
that commit on, every node write keeps the new index up to date. The build
then fills the index from the existing nodes in guarded chunks (each chunk
guards the `labels` and `props` of the nodes it indexes) and finally moves the
index from `indexes_building` to `indexes` in one commit. `drop_index`
removes it from both sets in one commit, after which no writer adds to its
keys. It then deletes every key of the index that the manifest `G:{g}:_propidx`
lists, and takes them out of the manifest. It does not work the keys out from
the values the nodes hold now: a node that changed or was deleted after the
index left the sets would keep its old entry. Every index key enters the
manifest in the same commit as its first member, so the manifest lists them
all.

`create_index` on an index that is not in use first takes it out of
`indexes_building` and clears its keys the same way, so a build or drop that
stopped part-way leaves nothing that the new index would return. An index
already in use is filled again as it is, so queries keep their results
meanwhile.

### Batches

Batch writes (`UNWIND ... CREATE`, bulk imports) are one guarded commit per
chunk. Each chunk is all or nothing, but a batch larger than one chunk is not:
another writer may commit between two chunks of the same batch.

---

## Registry Validation (SCARD Batching)

`active_label_names_on` and `active_reltype_names_on` previously issued one
`SCARD` per registry member — `N` round-trips per planner call. They now
pipeline all `SCARD` calls in a single slot-local `RedisPipeline`. Every key is
of the form `G:{g}:label:{label}` or `G:{g}:reltype:{type}`, so the batch
shares the `{g}` hash tag and dispatches in one round-trip.

### Why pipeline batching, not a TTL cache

A small in-process TTL cache on `(graph, label)` would also fix the
amplification, but it introduces a cache-coherence bug across cluster nodes:
a writer on node A could remove a label, while a reader on node B continues to
see it for the cache lifetime. The slot-local pipeline gives the same
round-trip win without a coherence problem, so the simpler design wins.

This is recorded in the implementation as the chosen option (a) from the
hardening package design doc.

---

## Pipeline Slot Guard

`RedisPipeline` now has an opt-in `key(&str)` builder method that records the
key into a tracked `Vec<String>` and forwards to the underlying `arg(...)`. At
`query()` time:

- `debug_assert!` all recorded keys share the same `{...}` hash tag.
- A pipeline that mixes `__sd2_registry:graphs` with any per-graph
  `G:{...}:*` key panics in debug and increments
  `sd2_redis_pipeline_cross_slot_total` in release.

Hot mutating call sites are migrated to use `.key()` for any argument that is a
Redis key. Legacy untyped `.arg()` sites remain valid (and exempt) — the guard
is positive enforcement on the paths most likely to regress, not a hard
rewrite. A unit test (`tests/pipeline_slot_guard.rs`) ensures cross-slot
pipelines and registry co-pipelining both panic in debug builds.

---

## Residual Risk

### Partial batch on failure (LOW)

A single node or edge write is one script, so it is applied whole or not at
all, even when the connection drops; the caller may then not learn whether it
was applied. A batch larger than one chunk is applied chunk by chunk, so a
failure part-way leaves the earlier chunks applied. Each chunk writes its
entities together with their manifest entries, so `delete_graph` can still
find and remove everything without a cluster-unsafe keyspace scan.

### Stale registry members (LOW)

Label and relationship-type registries may retain names whose backing sets are
now empty. This does not break planning because readers filter them against the
real per-label / per-reltype sets before use.

Explicit cleanup is available through the Redis-only
`POST /admin/graphs/{name}/audit` route and the underlying
`RedisGraphStore::audit_graph_metadata(..., repair=true)` API. That repair path
stays graph-scoped and takes the graph write lock, so it does not run alongside
other graph-level operations. Node and edge writes do not take that lock, so
the prune itself is a guarded commit: it removes a `_labels`, `_reltypes` or
`_propidx` member only while the backing set is still empty (or the propidx key
still absent), and reads again when a write got there first.

`_deleting` is treated more conservatively than the other registries: audit does
not resume deletion and does not clear an active marker while graph-owned
cleanup roots still exist. Even when those roots are already gone, audit only
reports `deletingOrphaned=true`; it does not auto-finalize delete state or
release the graph name for reuse.

### Large commits under steady writes (LOW)

A guarded commit fails when any state it guards changes before it lands, so
the larger the commit, the more often another writer gets there first. Two
commits are large: each chunk of an index build guards the `labels` and
`props` of up to `GQL_REDIS_INDEX_BATCH_SIZE` nodes (default 500), and
`DETACH DELETE` guards both adjacency sets of the node it deletes. Under the
graph lock these waited their turn; now, with steady writes to the indexed
label or to the edges of a busy node, they can lose every round for 30 s and
fail with `TransactionConflict`. The operator then sees
`redis_write_commit_exhausted_total` rise and a warning "write gave up". A
smaller `GQL_REDIS_INDEX_BATCH_SIZE` makes an index build less likely to
lose; retry a failed `create_index` once the writes have eased (it clears
what the failed build left, as above).

### Upgrading from a version with the graph write lock (MEDIUM)

Before guarded commits, node and edge writes took the graph lock, and the
graph-level operations relied on that: an older `create_index` fills the index
first and registers it afterwards, and an older `delete_graph` collects the
keys to delete before it sets `_deleting`. A new writer, which takes no lock,
can commit inside either window, and the index then misses the node, or the
delete leaves keys behind. Replace every instance at once, or run no
graph-level operation (`create_index`, `drop_index`, `delete_graph`, metadata
repair, `finalize_delete`) while any instance of the earlier version still
serves the same Redis.

### Graph registry remains separate from per-graph slot-local keys

`__sd2_registry:graphs` still has no graph hash tag and still lives in a
different slot. That is fine because it is never co-pipelined with per-graph
commands.

---

## The Write Lock

`G:{g}:write_lock` remains a CAS-protected distributed lock implemented in
`lock.rs`. Only graph-level operations take it: `create_graph`,
`delete_graph`, `create_index`, `drop_index`, metadata repair and
`finalize_delete`. Node and edge writes do not (see
[Guarded Commits](#guarded-commits)).

### Acquire

```text
SET G:{g}:write_lock <uuid-v4-token> NX PX 5000
```

### Release

```lua
if redis.call("GET", KEYS[1]) == ARGV[1] then
    return redis.call("DEL", KEYS[1])
else
    return 0
end
```

The release path is still cluster-safe because the Lua script operates on a
single slotted key.

### Renew

Long-running operations also renew the same lock token with a CAS-style TTL
refresh:

```lua
if redis.call("GET", KEYS[1]) == ARGV[1] then
    return redis.call("PEXPIRE", KEYS[1], ARGV[2])
else
    return 0
end
```

That keeps `create_index`, `drop_index` and `delete_graph` from silently
outliving their lease.

---

## Write-Lock Observability

Redis-backed deployments now emit write-lock lifecycle telemetry on the
existing `/metrics` surfaces:

- Bolt: `http://<host>:<BOLT_HEALTH_PORT>/metrics`
- sd2-api: `http://<host>:<GQL_API_PORT>/metrics`

The metrics intentionally use only low-cardinality labels. There is no graph
name, tenant, or user label on any of these series.

The write-lock series below cover graph-level operations only. Node and edge
writes take no lock; their retries are counted by two other series:

| Metric | Type | Meaning |
|--------|------|---------|
| `redis_write_commit_conflicts_total` | Counter | Guarded commits that found the state they read already changed and were computed again. Rises with the number of writers changing the same entities. |
| `redis_write_commit_exhausted_total` | Counter | Writes that gave up with `TransactionConflict` after their guards kept failing for 30 s. Should stay at zero. |

Graph-level write-lock series:

| Metric | Type | Meaning |
|--------|------|---------|
| `redis_write_lock_acquire_attempts_total` | Counter | Writes that entered lock acquisition. |
| `redis_write_lock_acquire_successes_total` | Counter | Writes that acquired the lock and entered the mutation body. |
| `redis_write_lock_acquire_contention_total` | Counter | Writes that saw at least one contended acquire attempt before eventual success or failure. |
| `redis_write_lock_contention_failures_total` | Counter | Writes that exhausted retries because the lock stayed contended. |
| `redis_write_lock_acquire_wait_seconds` | Histogram | Time spent waiting for acquisition, recorded for both successful and failed lock attempts. |
| `redis_write_lock_renew_successes_total` | Counter | Successful lease renewals during long-running writes. |
| `redis_write_lock_renew_failures_total` | Counter | Failed renewals. |
| `redis_write_lock_release_successes_total` | Counter | Successful releases after write completion. |
| `redis_write_lock_release_failures_total` | Counter | Failed releases after write completion. If the write body had already failed before release, this counter still increments even though no extra conflict outcome is emitted. |
| `redis_write_lock_hold_seconds` | Histogram | Time the write actually held the lock before release. |
| `redis_write_lock_conflict_outcomes_total{stage="renew"\| "release"}` | Counter | Lease-loss outcomes that were intentionally surfaced as `TransactionConflict`. |
| `redis_write_lock_backend_failures_total{stage="acquire"\| "renew"\| "release"}` | Counter | Redis/pool/backend failures on the coordination path, split by lifecycle stage. |

### How to interpret them

- If `redis_write_lock_acquire_contention_total` and
  `redis_write_lock_acquire_wait_seconds` rise while
  `redis_write_lock_backend_failures_total` stays flat, the coordination path is
  busy but Redis is probably healthy. The hot graph is the bottleneck.
- If `redis_write_lock_contention_failures_total` rises, writers are timing out
  under contention rather than merely waiting longer.
- If `redis_write_lock_backend_failures_total{stage="acquire"}` rises, that is a
  real coordination-path backend problem such as Redis unavailability, routing
  trouble, or pool failure.
- If `redis_write_lock_conflict_outcomes_total` rises, SedanDelivery lost lock
  ownership mid-write and deliberately failed closed instead of returning a
  false success.

This distinction matters because the public Bolt error surface still keeps the
broader storage error model. A write-lock timeout and a real Redis failure can
both produce a generic storage/backend-looking client error, but `/metrics`
separates them into contention, conflict, and backend categories.

---

## Delete Size Guard

`delete_graph` now uses `SCARD` to preflight both the node and edge manifests
before it sets `G:{g}:_deleting` or removes the graph from
`__sd2_registry:graphs`. If either set exceeds the built-in
`MAX_NODES_FOR_DELETE` threshold, the operation is rejected immediately with
`StorageError::DeleteGraphTooLarge`. Only graphs that pass that bound load the
full manifests with `SMEMBERS` for cleanup enumeration.

The same compile-time limit is used for both node and edge
manifests:

| Guarded manifest | Limit source | Current value |
|------------------|-------------|---------------|
| Node IDs (`G:{g}:nodes`) | `sd2_redis_store::MAX_NODES_FOR_DELETE` | `100_000` |
| Edge IDs (`G:{g}:edges`) | `sd2_redis_store::MAX_NODES_FOR_DELETE` | `100_000` |

No `_deleting` marker is set and no graph metadata is removed when the size
guard fires, so the graph remains fully intact and visible.

### Why the guard exists

`delete_graph` walks the full per-graph key space — nodes, edges, adjacency
sets, label sets, and property-index keys — while holding the per-graph write
lock. For very large graphs, that cleanup can outlive the lock TTL and turn a
best-effort delete into a partially applied mutation.

Rejecting oversized graphs before cleanup starts is safer than beginning the
walk and losing the lease midway through. The typed error makes that refusal
explicit to callers instead of disguising it as a generic backend failure.

### HTTP and Bolt contract

The REST API maps `StorageError::DeleteGraphTooLarge` to **HTTP 413 Payload Too
Large** with a stable error token:

```json
{
  "error": "graph_too_large_for_delete",
  "message": "graph 'bigdata' is too large for atomic deletion; use selective deletion instead"
}
```

The Bolt bridge maps the same condition to:

```text
Neo.ClientError.Database.DeleteGraphTooLarge
```

Both wire contracts intentionally omit the internal node/edge count and the
configured threshold value. Those details remain available in the internal
`StorageError::DeleteGraphTooLarge` variant for logs and tests, but they are not
surfaced to clients.

### Operator guidance

If the size guard fires, delete the graph selectively in batches or use an
offline cleanup tool. This branch does not expose a runtime environment
variable for the delete threshold; the limit is the compile-time constant
`MAX_NODES_FOR_DELETE`.

---

## Runbook: Clearing a Stuck `_deleting` Marker

When a `delete_graph` is interrupted after the `G:{g}:_deleting` marker is set
but before cleanup finishes, the graph name remains held: `create_graph(g)` is
rejected and reads treat the graph as gone. The audit endpoint will report this
as `deletingOrphaned=true`, but it never clears the marker on its own.

### Symptoms

- `POST /admin/graphs/<name>/audit` returns `"deletingOrphaned": true`
- Bolt clients receive `Neo.ClientError.Database.GraphNotFound` for `<name>`
- `CREATE GRAPH <name>` returns `409 Conflict` / `-DELETING <name>`

### Procedure

1. **Confirm orphaned state.** Run audit twice, several seconds apart, to rule
   out a slow in-flight delete:

   ```bash
   curl -X POST 'http://<api>:3001/admin/graphs/<name>/audit' | jq .
   sleep 5
   curl -X POST 'http://<api>:3001/admin/graphs/<name>/audit' | jq .
   ```

   Both must report `"deletingOrphaned": true`. If the second call shows
   `false` or the registry counts shrink, a delete is still progressing — wait
   for it to finish.

2. **Verify no other operator is finalizing.** `finalize-delete` is
   idempotent, but coordinated operator action prevents duplicate audit log
   entries.

3. **Run finalize-delete with explicit confirmation:**

   ```bash
   curl -X POST 'http://<api>:3001/admin/graphs/<name>/finalize-delete?confirm=true'
   ```

   Expected response:

   ```json
   {
     "graph": "<name>",
     "finalized": true,
     "deletedKeys": ["G:{<name>}:_deleting"],
     "registryRemovedFrom": "__sd2_registry:graphs"
   }
   ```

4. **Verify reuse.** `CREATE GRAPH <name>` should now succeed.

### Failure modes during the runbook

| Response | Meaning | Action |
|---|---|---|
| `400 confirmation_required` | `?confirm=true` missing | Re-run with the query string |
| `409 graph_not_orphaned` | A delete resumed between audit and finalize | Re-run audit; do not retry finalize |
| `423 lock_fenced` | Another operator finalized concurrently | Re-run audit; the marker is likely already gone |
| `404` after success | Re-running finalize | Idempotent; treat as success |
| `500` | Redis/backend failure mid-sweep | Retry; the operation is idempotent |

The endpoint and its semantics are documented in full at
[Admin API → finalize-delete](admin-api#post-admingraphsnamefinalize-delete).

---

## Verification

The cluster consistency hardening package is validated at four layers:

### Store-level tests

```bash
cargo test -p sd2-redis-store
```

In addition to the pre-existing suites, this now runs:

- `tests/concurrent_writers.rs`: thirty writers on one graph are never
  refused and lose no write; a held graph lock does not hold up node and edge
  writes; an index built during writes matches the nodes; writers racing
  `delete_graph` leave no key behind; edge batches whose end nodes are deleted
  fail at once
- `tests/pipeline_slot_guard.rs` — cross-slot pipeline panics in debug;
  registry co-pipelining is rejected
- `tests/finalize_delete.rs` — happy path, 409 on live graph, idempotent 404,
  fence-race 423

### Real cluster regression tests

Run `tests/cluster_pipeline.rs` against a real cluster exposed via
`GQL_REDIS_CLUSTER_NODES`:

```bash
GQL_REDIS_CLUSTER_NODES="redis://127.0.0.1:7100,redis://127.0.0.1:7101,redis://127.0.0.1:7102" \
  cargo test -p sd2-redis-store --test cluster_pipeline -- --ignored --nocapture
```

These tests cover:

- pipelined node/edge reads
- batch write paths
- graph metadata reads
- `DROP INDEX`
- `DELETE GRAPH`

### Public Bolt path under resharding

```bash
VALKEY_PASSWORD='change-me' BOLT_PASSWORD='change-me' \
  ./scripts/test-resharding-resilience.sh
```

The script defaults to `docker-compose.cluster.yml`, but CI can override
`COMPOSE_FILE` and set `CI_PREBUILD_BOLT=1` to reuse a host-built Bolt image.
Build that image with `./scripts/build-prebuilt-bolt-image.sh` and combine
`docker-compose.cluster.yml:docker-compose.cluster.ci.yml`.

The validated result for the final fix was:

- slot ownership changed from the source master to the destination master
- `0` write errors from the live Bolt load generator
- `0` read-check errors during the reshard window
- `0` label-mutation errors during the reshard window
- post-reshard read-back matched the write count
- `0` backend errors reported via `/metrics`

### External write-lock telemetry check

```bash
./scripts/test-write-lock-metrics.sh
```

This validator starts a local Redis-backed Bolt instance, forces both transient
and sustained write-lock contention through Bolt (with `CREATE INDEX`, a
graph-level operation), and confirms `/metrics`
classifies successful lock acquisition, contention timeouts, and genuine
acquire-stage backend failures separately.

---

## See Also

- [Cluster Consistency Contract](cluster-consistency-contract)
- [ADR-005: Redis Cluster Routing Safety](ADR-005-cluster-pipeline-atomicity)
- [Redis Cluster Mode](cluster-mode)
- [Redis Key Schema](redis-key-schema)
- [Admin API](admin-api)
