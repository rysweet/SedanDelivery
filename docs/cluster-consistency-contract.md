---
layout: default
title: Cluster Consistency Contract
---

# Cluster Consistency Contract

The user-facing guarantees SedanDelivery makes about Redis-backed cluster
deployments after the **cluster consistency hardening** package.

This document is the canonical contract that the Bolt spec, the REST API docs,
and the Redis module command set all defer to.

## Contents

- [Scope](#scope)
- [Per-Graph Serializability](#per-graph-serializability)
- [No Cross-Graph Transactions](#no-cross-graph-transactions)
- [Stale-Writer Rejection](#stale-writer-rejection)
- [Write Atomicity](#write-atomicity)
- [Behavior Under Failure](#behavior-under-failure)
- [Error Surfaces](#error-surfaces)
- [Audit and Repair Endpoints](#audit-and-repair-endpoints)
- [What This Contract Does Not Promise](#what-this-contract-does-not-promise)

---

## Scope

This contract applies to:

- Redis-backed deployments (`RedisGraphStore`), in both standalone and Redis
  Cluster mode
- All four network surfaces: Bolt v4.4, REST, Gremlin, and the Redis module
  commands (`GQL.QUERY`, `GQL.MUTATE`)

Embedded and in-memory deployments are stricter (single-process) and inherit
these guarantees trivially.

---

## Per-Graph Serializability

For any one named graph, concurrent writes are **serializable** with respect
to each other, one storage operation (create, update, label change, delete) at
a time. The mechanism is:

1. **Guarded commits.** Each node or edge write reads without a lock and
   sends its changes as one slot-local Lua script that first checks the state
   the changes were computed from. If that state changed, nothing is written
   and the write is computed again from fresh reads. The write therefore takes
   effect as if it had run alone at the moment its script ran.
2. **Per-graph write lock** at `G:{g}:write_lock`, taken only by graph-level
   operations (`create_graph`, `delete_graph`, `create_index`, `drop_index`,
   metadata repair, `finalize_delete`), which serializes them among
   themselves.
3. **Fence counter** at `G:{g}:write_lock_fence`, moved on by every
   graph-level operation and when a deleted graph's `_deleting` marker is
   cleared. Every node and edge write guards it, so no write lands in a graph
   that was deleted after the write checked it.

Writers on one graph do not wait for each other and are not refused because
another writer was busy. Two writes to the same entity take turns; a write
whose guards keep failing for 30 s fails with `TransactionConflict`.

Reads are not lock-coordinated. A read returns a consistent view as of the
moment its component commands executed; readers may observe any write that
completed before them.

---

## No Cross-Graph Transactions

There is **no** atomic multi-graph mutation primitive. Specifically:

- Bolt `BEGIN` / `COMMIT` over multiple graph names is not supported. A Bolt
  session is scoped to a single `database` field per `RUN`.
- A query that writes to graphs `A` and `B` is two independent serialized
  writes, one against `A` and one against `B`. A failure between them leaves
  one applied and the other not.
- Redis module commands (`GQL.QUERY`, `GQL.MUTATE`) operate against a single
  graph per call. Multi-graph mutation in a single command is not supported and
  is rejected with the surface's standard "unsupported operation" error.

This is a deliberate property of the slot-local cluster design: every per-graph
key uses the `{g}` hash tag, and Redis Cluster's atomicity unit is a single
slot.

If you need atomicity across two graphs, model them as one graph with a label
discriminator.

---

## Stale-Writer Rejection

A writer that stalls between its reads and its commit cannot land a stale
write: its commit's guards compare the entities it read, the graph's fence
counter and the `_deleting` marker with their values at commit time, inside
the same script that applies the changes. If anything moved, nothing is
written and the write is computed again (or fails with `GraphNotFound`,
`NodeNotFound` or `ConstraintViolation` when it can no longer succeed). There
is no lease to lose, so this holds however long the writer stalls.

Graph-level operations still hold a UUID lease on `G:{g}:write_lock`, renewed
at roughly `lock_ttl / 3`; an operation that loses its lease fails with
`TransactionConflict` instead of reporting a false success.

---

## Write Atomicity

Every single node or edge write is atomic per Redis slot:

| Operation | Atomic across |
|---|---|
| `CREATE (n:Label1:Label2 {props})` (single node) | node hash + nodes set + per-label sets + label registry + property-index entries |
| `CREATE (a)-[:R {props}]->(b)` (single edge) | edge hash + edges set + per-reltype set + outbound adjacency + inbound adjacency + reltype registry |
| `SET`, `REMOVE` of properties or labels | node or edge hash + label sets + property-index entries |
| `DELETE`, `DETACH DELETE` | node hash + its sets and index entries + (with `DETACH`) every edge removed |

Because all keys of a commit share the `{g}` hash tag, the script executes
inside a single Redis slot and is fully atomic. A `MATCH (n:Label)` never sees
`n` before its label set was updated, and a `MATCH (a)-[:R]->(b)` never sees
the edge hash before both adjacency entries were written.

### Batches

Multi-row `UNWIND ... CREATE` of nodes or edges and bulk imports are one
guarded commit per chunk of `GQL_REDIS_BATCH_PIPELINE_CHUNK_SIZE` rows. Each
chunk is atomic; a batch of more than one chunk is not, and another writer may
commit between two of its chunks. The `delete_graph` cleanup walk runs under
the graph lock with plain commands.

---

## Behavior Under Failure

| Failure | Visible result | Recovery |
|---|---|---|
| Writer crashes mid-batch | Earlier chunks applied, later ones not; each chunk is whole | None required for consistency; re-run the rest of the batch |
| TCP drop during a node or edge write | The script either ran whole or did not run | None required |
| Two writers change the same entity | One commits, the other reads again and commits after it | None required |
| Graph-level operation loses its lease | It fails with `TransactionConflict` | Retry the operation |
| `delete_graph` interrupted before the marker is cleared | Graph stuck in `_deleting` state; new `create_graph` of the same name is rejected | Operator runs `POST /admin/graphs/{name}/finalize-delete?confirm=true` after audit reports `deletingOrphaned=true` |
| Cluster reshard in flight | Pipelines and commit scripts retry through `cluster_pipe()` MOVED handling | None required |

---

## Error Surfaces

Node and edge writes report:

| Condition | Error |
|---|---|
| The graph is gone, or is being deleted | `GraphNotFound` |
| A node the write needs is gone | `NodeNotFound` / `EdgeNotFound` |
| An injected or allocated ID is already taken | `ConstraintViolation` |
| The guards kept failing for 30 s | `TransactionConflict` |

`StorageError::LockFenced` and its mappings (REST `423 Locked`, Bolt
`Neo.TransientError.Transaction.LockClientStopped`, Redis module `-FENCED`)
remain defined, but the Redis store no longer returns it.

### Metrics

```
redis_write_commit_conflicts_total
redis_write_commit_exhausted_total
```

The first counts commits that were computed again because another writer got
there first; the second counts writes that gave up with `TransactionConflict`.
Neither is counted in `sedandelivery_bolt_backend_errors_total`.

---

## Audit and Repair Endpoints

| Endpoint | Purpose | Required state |
|---|---|---|
| `POST /admin/graphs/{name}/audit` | Detect stale registry members and orphaned `_deleting` markers | Any |
| `POST /admin/graphs/{name}/audit?repair=true` | Prune stale `_labels`, `_reltypes`, `_propidx` members (graph write lock, plus a guarded commit per prune) | Graph exists |
| `POST /admin/graphs/{name}/finalize-delete?confirm=true` | Clear an orphaned `_deleting` marker and release the graph name | Audit must report `deletingOrphaned=true` |

See [Admin API](admin-api) for full request/response schemas and
[Cluster Write Safety — Stuck `_deleting` Runbook](cluster-write-safety#runbook-clearing-a-stuck-_deleting-marker)
for the operational procedure.

---

## What This Contract Does Not Promise

- **No snapshot isolation across graphs.** Two reads against different graphs
  may straddle a writer that completed between them.
- **No global ordering across graphs.** Wall-clock ordering of writes to
  different graphs is not preserved by the storage layer.
- **No durability beyond Redis's own AOF/RDB configuration.** SedanDelivery
  does not add a write-ahead log on top of Redis Cluster.
- **No automatic finalize of stuck deletes.** `finalize-delete` is always an
  operator-confirmed action; audit will never clear `_deleting` on its own.
- **No atomicity across chunks of a batch.** Each chunk of a batch is atomic,
  but a batch larger than one chunk is not, and other writers may commit
  between its chunks.

---

## See Also

- [Cluster Write Safety](cluster-write-safety)
- [Redis Cluster Mode](cluster-mode)
- [Admin API](admin-api)
- [ADR-005: Redis Cluster Routing Safety](ADR-005-cluster-pipeline-atomicity)
- [Bolt Spec — Consistency Contract](specs/sedandelivery-bolt-spec#consistency-contract)
