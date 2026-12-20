// tests/concurrent_writers.rs
//
// Many writers on one graph at once, with no graph-wide write lock.
//
// Every entity write (create, update, label change, delete) is one
// all-or-nothing Lua step that first checks the state it was computed from
// and retries internally when another writer changed that state in between.
// No entity write takes `G:{g}:write_lock`, so writers on one graph neither
// wait for each other nor are refused because the lock stayed busy.
//
// `entity_writes_take_no_graph_write_lock` runs everywhere. The other tests
// need a running Redis or Valkey and are `#[ignore]`d:
//
//     GQL_REDIS_URL=redis://127.0.0.1:6379 \
//       cargo test -p sd2-redis-store --test concurrent_writers -- --ignored
//
// Against a cluster, also set `GQL_REDIS_CLUSTER_NODES`: the store then runs
// in cluster mode and the tests read its keys through a cluster connection.

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use redis::Client;
use uuid::Uuid;

use cypher_core::storage::{GraphStore, NodeId, RangeQuery};
use cypher_core::types::Value;
use sd2_redis_store::RedisGraphStore;

/// The number of writers that work on one graph at the same time.
const WRITERS: usize = 30;
/// Nodes each writer creates in `thirty_writers_on_one_graph_are_never_refused`.
const PER_WRITER: usize = 20;

macro_rules! source {
    ($path:literal) => {
        (
            $path,
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/", $path)),
        )
    };
}

/// Every source file that implements an entity write.
const ENTITY_WRITE_SOURCES: [(&str, &str); 9] = [
    source!("writes/nodes/create.rs"),
    source!("writes/nodes/properties.rs"),
    source!("writes/nodes/labels.rs"),
    source!("writes/nodes/delete.rs"),
    source!("writes/nodes/batch.rs"),
    source!("writes/edges/create.rs"),
    source!("writes/edges/properties.rs"),
    source!("writes/edges/delete.rs"),
    source!("writes/edges/batch.rs"),
];

fn strip_line_comments(source: &str) -> String {
    source
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n")
}

fn redis_url() -> String {
    std::env::var("GQL_REDIS_URL")
        .or_else(|_| std::env::var("REDIS_URL"))
        .expect("GQL_REDIS_URL or REDIS_URL must be set for the ignored live tests")
}

fn store() -> RedisGraphStore {
    redis_url();
    RedisGraphStore::from_env().expect("store should initialize from env")
}

fn unique_graph(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

fn props(entries: &[(&str, Value)]) -> IndexMap<String, Value> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.clone()))
        .collect()
}

fn int(value: usize) -> Value {
    Value::Int(i64::try_from(value).expect("test values fit in i64"))
}

/// Runs `work(writer)` on `WRITERS` threads that start together and returns
/// every error they reported, as text.
fn run_writers<F>(work: F) -> Vec<String>
where
    F: Fn(usize, &mut Vec<String>) + Send + Sync + 'static,
{
    let barrier = Arc::new(Barrier::new(WRITERS));
    let work = Arc::new(work);
    let handles: Vec<_> = (0..WRITERS)
        .map(|writer| {
            let barrier = Arc::clone(&barrier);
            let work = Arc::clone(&work);
            std::thread::spawn(move || {
                let mut refused = Vec::new();
                barrier.wait();
                work(writer, &mut refused);
                refused
            })
        })
        .collect();
    handles
        .into_iter()
        .flat_map(|handle| handle.join().expect("writer thread should not panic"))
        .collect()
}

#[test]
fn entity_writes_take_no_graph_write_lock() {
    for (path, source) in ENTITY_WRITE_SOURCES {
        let code = strip_line_comments(source);
        for lock_call in [
            "with_write_lock(",
            "with_graph_write_lock(",
            "key_graph_lock(",
            "renew_lock(",
        ] {
            assert!(
                !code.contains(lock_call),
                "{path} still takes or renews a write lock (`{lock_call}`): entity writes must \
                 commit as one guarded step without the graph lock"
            );
        }
    }
}

/// Thirty writers create nodes and edges in one graph and all update the
/// same node at once. No call is refused, and no write is lost.
#[test]
#[ignore = "requires a running Redis at GQL_REDIS_URL or REDIS_URL"]
fn thirty_writers_on_one_graph_are_never_refused() {
    let store = store();
    let graph = unique_graph("thirty-writers");
    store.create_graph(&graph).expect("create graph");
    store
        .create_index(&graph, "Item", "owner")
        .expect("create index");
    let hub = store
        .create_node(&graph, vec!["Hub".to_string()], IndexMap::new())
        .expect("create hub");

    let started = Instant::now();
    let (writer_store, writer_graph) = (store.clone(), graph.clone());
    let refused = run_writers(move |writer, refused| {
        let mut previous: Option<NodeId> = None;
        for step in 0..PER_WRITER {
            match writer_store.create_node(
                &writer_graph,
                vec!["Item".to_string()],
                props(&[("owner", int(writer)), ("step", int(step))]),
            ) {
                Ok(id) => {
                    if let Some(previous) = previous {
                        if let Err(err) = writer_store.create_edge(
                            &writer_graph,
                            previous,
                            id,
                            "NEXT".to_string(),
                            IndexMap::new(),
                        ) {
                            refused.push(format!("create_edge: {err}"));
                        }
                    }
                    previous = Some(id);
                }
                Err(err) => refused.push(format!("create_node: {err}")),
            }
            // Every writer changes the same node: a read-modify-write of one hash.
            let key = format!("w{writer}s{step}");
            if let Err(err) =
                writer_store.set_node_properties(&writer_graph, hub, props(&[(&key, int(step))]))
            {
                refused.push(format!("set_node_properties: {err}"));
            }
        }
    });
    let elapsed = started.elapsed();
    assert!(
        refused.is_empty(),
        "{} of {} writes were refused; the first: {:?}",
        refused.len(),
        WRITERS * PER_WRITER * 3 - WRITERS,
        refused.first()
    );
    eprintln!(
        "[concurrent_writers] {} writes by {WRITERS} writers in {elapsed:?}",
        WRITERS * PER_WRITER * 3 - WRITERS
    );

    let hub_node = store
        .get_node(&graph, hub)
        .expect("read hub")
        .expect("hub exists");
    assert_eq!(
        hub_node.properties.len(),
        WRITERS * PER_WRITER,
        "every update of the shared node is kept"
    );
    assert_eq!(
        store
            .find_nodes_by_label(&graph, "Item")
            .expect("label scan")
            .len(),
        WRITERS * PER_WRITER
    );
    for writer in 0..WRITERS {
        let owner = int(writer);
        let found = store
            .find_nodes_by_label_and_property(&graph, "Item", "owner", RangeQuery::Eq(&owner))
            .expect("index lookup");
        assert_eq!(found.len(), PER_WRITER, "index entries of writer {writer}");
    }
    assert_eq!(
        store
            .find_edges_by_type(&graph, "NEXT")
            .expect("edge scan")
            .len(),
        WRITERS * (PER_WRITER - 1)
    );
    store.delete_graph(&graph).expect("delete graph");
}

/// A graph write lock held by someone else does not hold up entity writes.
#[test]
#[ignore = "requires a running Redis at GQL_REDIS_URL or REDIS_URL"]
fn a_held_graph_write_lock_does_not_hold_up_entity_writes() {
    let store = store();
    let graph = unique_graph("held-lock");
    store.create_graph(&graph).expect("create graph");
    let prefix = std::env::var("GQL_REDIS_KEY_PREFIX").unwrap_or_default();
    let lock_key = format!("{prefix}G:{{{graph}}}:write_lock");
    let mut conn = redis_conn();
    let set: Option<String> = redis::cmd("SET")
        .arg(&lock_key)
        .arg("someone-else")
        .arg("NX")
        .arg("PX")
        .arg(30_000)
        .query(&mut *conn)
        .expect("hold the graph lock");
    assert_eq!(set.as_deref(), Some("OK"));

    let started = Instant::now();
    let a = store
        .create_node(
            &graph,
            vec!["P".to_string()],
            props(&[("name", Value::Str("a".into()))]),
        )
        .expect("create_node while the graph lock is held");
    let b = store
        .create_node(&graph, vec!["P".to_string()], IndexMap::new())
        .expect("create_node while the graph lock is held");
    let edge = store
        .create_edge(&graph, a, b, "KNOWS".to_string(), IndexMap::new())
        .expect("create_edge while the graph lock is held");
    store
        .set_node_properties(&graph, a, props(&[("age", Value::Int(3))]))
        .expect("set_node_properties while the graph lock is held");
    store
        .add_node_labels(&graph, a, &["Q".to_string()])
        .expect("add_node_labels while the graph lock is held");
    store
        .set_edge_properties(&graph, edge, props(&[("since", Value::Int(1))]))
        .expect("set_edge_properties while the graph lock is held");
    store
        .batch_create_nodes(&graph, vec![(vec!["P".to_string()], IndexMap::new()); 3])
        .expect("batch_create_nodes while the graph lock is held");
    store
        .delete_edge(&graph, edge)
        .expect("delete_edge while the graph lock is held");
    store
        .delete_node(&graph, b, true)
        .expect("delete_node while the graph lock is held");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "entity writes waited {elapsed:?} for a graph lock they do not take"
    );
    let node = store.get_node(&graph, a).expect("read").expect("a exists");
    assert_eq!(node.properties.get("age"), Some(&Value::Int(3)));
    assert!(node.labels.contains(&"Q".to_string()));

    redis::cmd("DEL")
        .arg(&lock_key)
        .query::<()>(&mut *conn)
        .expect("release the held lock");
    store.delete_graph(&graph).expect("delete graph");
}

/// A property index built while thirty writers create and change nodes ends
/// up holding exactly the nodes' final values.
#[test]
#[ignore = "requires a running Redis at GQL_REDIS_URL or REDIS_URL"]
fn an_index_built_during_writes_matches_the_nodes() {
    let store = store();
    let graph = unique_graph("index-during-writes");
    store.create_graph(&graph).expect("create graph");

    let (writer_store, writer_graph) = (store.clone(), graph.clone());
    let index_store = store.clone();
    let index_graph = graph.clone();
    let indexer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        index_store.create_index(&index_graph, "Item", "owner")
    });
    let refused = run_writers(move |writer, refused| {
        for step in 0..PER_WRITER {
            match writer_store.create_node(
                &writer_graph,
                vec!["Item".to_string()],
                props(&[("owner", int(writer)), ("step", int(step))]),
            ) {
                Ok(id) => {
                    if let Err(err) = writer_store.set_node_properties(
                        &writer_graph,
                        id,
                        props(&[("owner", int(writer + 1000))]),
                    ) {
                        refused.push(format!("set_node_properties: {err}"));
                    }
                }
                Err(err) => refused.push(format!("create_node: {err}")),
            }
        }
    });
    indexer
        .join()
        .expect("indexer thread should not panic")
        .expect("create_index");
    assert!(refused.is_empty(), "refused writes: {refused:?}");

    for writer in 0..WRITERS {
        let old = int(writer);
        let new = int(writer + 1000);
        let stale = store
            .find_nodes_by_label_and_property(&graph, "Item", "owner", RangeQuery::Eq(&old))
            .expect("index lookup");
        assert!(
            stale.is_empty(),
            "writer {writer}: the index still lists {} nodes under their old value",
            stale.len()
        );
        let current = store
            .find_nodes_by_label_and_property(&graph, "Item", "owner", RangeQuery::Eq(&new))
            .expect("index lookup");
        assert_eq!(current.len(), PER_WRITER, "writer {writer}: current values");
    }
    store.delete_graph(&graph).expect("delete graph");
}

/// Rounds of `writers_racing_a_graph_delete_leave_no_keys_behind`.
const DELETE_ROUNDS: usize = 25;
/// Writers per round of `writers_racing_a_graph_delete_leave_no_keys_behind`.
const DELETE_RACE_WRITERS: usize = 16;
/// The longest a write may take to give up once its graph or node is gone.
const PROMPT: Duration = Duration::from_secs(5);

/// A connection for the tests' own reads of the store's keys. With
/// `GQL_REDIS_CLUSTER_NODES` set, the store runs in cluster mode and a
/// graph's keys can live on any node, so the reads go through a cluster
/// connection; otherwise they go to `GQL_REDIS_URL`.
fn redis_conn() -> Box<dyn redis::ConnectionLike> {
    if let Ok(nodes) = std::env::var("GQL_REDIS_CLUSTER_NODES") {
        let nodes: Vec<&str> = nodes.split(',').map(str::trim).collect();
        return Box::new(
            redis::cluster::ClusterClient::new(nodes)
                .expect("cluster client")
                .get_connection()
                .expect("cluster connection"),
        );
    }
    Box::new(
        Client::open(redis_url().as_str())
            .expect("redis client")
            .get_connection()
            .expect("redis connection"),
    )
}

fn key_prefix() -> String {
    std::env::var("GQL_REDIS_KEY_PREFIX").unwrap_or_default()
}

/// Writers that are creating nodes and edges while their graph is deleted
/// stop at once with `GraphNotFound` or `NodeNotFound`, and no key of the
/// graph is left behind once they have stopped (apart from the graph lock's
/// fence counter, which outlives the graph on purpose).
#[test]
#[ignore = "requires a running Redis at GQL_REDIS_URL or REDIS_URL"]
fn writers_racing_a_graph_delete_leave_no_keys_behind() {
    let store = store();
    let mut conn = redis_conn();
    let prefix = key_prefix();
    for round in 0..DELETE_ROUNDS {
        let graph = unique_graph("delete-race");
        store.create_graph(&graph).expect("create graph");
        let barrier = Arc::new(Barrier::new(DELETE_RACE_WRITERS + 1));
        let handles: Vec<_> = (0..DELETE_RACE_WRITERS)
            .map(|writer| {
                let store = store.clone();
                let graph = graph.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let started = Instant::now();
                    let mut last: Option<NodeId> = None;
                    loop {
                        if started.elapsed() > Duration::from_secs(60) {
                            return (None, Instant::now());
                        }
                        let id = match store.create_node(
                            &graph,
                            vec!["Item".to_string()],
                            props(&[("writer", int(writer))]),
                        ) {
                            Ok(id) => id,
                            Err(error) => return (Some(error), Instant::now()),
                        };
                        if let Some(previous) = last {
                            if let Err(error) =
                                store.create_edge(&graph, previous, id, "NEXT".into(), props(&[]))
                            {
                                return (Some(error), Instant::now());
                            }
                        }
                        last = Some(id);
                    }
                })
            })
            .collect();
        barrier.wait();
        std::thread::sleep(Duration::from_millis(1 + (round % 4) as u64));
        store.delete_graph(&graph).expect("delete_graph");
        let deleted_at = Instant::now();

        for handle in handles {
            let (error, stopped_at) = handle.join().expect("writer thread should not panic");
            let error = error.expect("a writer kept writing for 60 s after its graph was deleted");
            assert!(
                matches!(
                    error,
                    cypher_core::error::StorageError::GraphNotFound { .. }
                        | cypher_core::error::StorageError::NodeNotFound { .. }
                ),
                "round {round}: a writer stopped with {error:?}, not GraphNotFound or NodeNotFound"
            );
            assert!(
                stopped_at.saturating_duration_since(deleted_at) < PROMPT,
                "round {round}: a writer took {:?} to stop after its graph was deleted",
                stopped_at.saturating_duration_since(deleted_at)
            );
        }

        let fence = format!("{prefix}G:{{{graph}}}:write_lock_fence");
        let mut left: Vec<String> = redis::cmd("KEYS")
            .arg(format!("{prefix}G:{{{graph}}}:*"))
            .query(&mut *conn)
            .expect("list the graph's keys");
        left.retain(|key| key != &fence);
        left.sort();
        assert!(
            left.is_empty(),
            "round {round}: writers racing delete_graph left {} keys behind, e.g. {:?}",
            left.len(),
            &left[..left.len().min(5)]
        );
    }
}

/// Batches of edges whose end nodes are being deleted meanwhile either
/// succeed or fail at once with `NodeNotFound`, and no edge is left pointing
/// at a node that no longer exists.
#[test]
#[ignore = "requires a running Redis at GQL_REDIS_URL or REDIS_URL"]
fn batch_edges_whose_endpoint_is_deleted_fail_at_once() {
    const NODES: usize = 300;
    const BATCHES: usize = 40;
    const EDGES_PER_BATCH: usize = 40;
    let store = store();
    let graph = unique_graph("edge-batch-delete");
    store.create_graph(&graph).expect("create graph");
    let ids: Arc<Vec<NodeId>> = Arc::new(
        store
            .batch_create_nodes(
                &graph,
                (0..NODES)
                    .map(|n| (vec!["Item".to_string()], props(&[("n", int(n))])))
                    .collect(),
            )
            .expect("create the nodes"),
    );

    let deleter = {
        let (store, graph, ids) = (store.clone(), graph.clone(), Arc::clone(&ids));
        std::thread::spawn(move || {
            for id in ids.iter() {
                store
                    .delete_node(&graph, *id, true)
                    .expect("detach-delete a node");
            }
        })
    };
    let failures = run_writers({
        let (store, graph, ids) = (store.clone(), graph.clone(), Arc::clone(&ids));
        move |writer, failures| {
            for batch in 0..BATCHES {
                let edges = (0..EDGES_PER_BATCH)
                    .map(|k| {
                        let src = ids[(writer * 7 + batch * 13 + k * 3) % NODES];
                        let dst = ids[(writer * 11 + batch * 5 + k * 17 + 1) % NODES];
                        (src, dst, "LINK".to_string(), props(&[]))
                    })
                    .collect();
                let started = Instant::now();
                let result = store.batch_create_edges(&graph, edges);
                let took = started.elapsed();
                match result {
                    Ok(_) | Err(cypher_core::error::StorageError::NodeNotFound { .. }) => {}
                    Err(error) => failures.push(format!("writer {writer}: {error:?}")),
                }
                if took >= PROMPT {
                    failures.push(format!("writer {writer}: a batch took {took:?}"));
                }
            }
        }
    });
    deleter.join().expect("deleter should not panic");
    assert!(
        failures.is_empty(),
        "{} edge batches failed or hung while their end nodes were deleted; the first: {}",
        failures.len(),
        failures[0]
    );

    let prefix = key_prefix();
    let mut conn = redis_conn();
    let edges: Vec<String> = redis::cmd("SMEMBERS")
        .arg(format!("{prefix}G:{{{graph}}}:edges"))
        .query(&mut *conn)
        .expect("read the edge manifest");
    for edge in edges {
        let (src, dst): (String, String) = redis::cmd("HMGET")
            .arg(format!("{prefix}G:{{{graph}}}:edge:{edge}"))
            .arg("src")
            .arg("dst")
            .query(&mut *conn)
            .expect("read an edge");
        for node in [src, dst] {
            let exists: i64 = redis::cmd("EXISTS")
                .arg(format!("{prefix}G:{{{graph}}}:node:{node}"))
                .query(&mut *conn)
                .expect("check an end node");
            assert_eq!(
                exists, 1,
                "edge {edge} points at node {node}, which was deleted"
            );
        }
    }
    store.delete_graph(&graph).expect("delete graph");
}

/// An edge that another writer puts inside the IDs an edge batch has reserved,
/// before the batch writes them, is never overwritten: the batch fails with
/// `ConstraintViolation`, and the edge keeps its own ends and type.
#[test]
#[ignore = "requires a running Redis at GQL_REDIS_URL or REDIS_URL"]
fn an_edge_batch_never_overwrites_an_edge_written_inside_its_reserved_ids() {
    const RESERVED_AFTER: u64 = 100;
    const TAKEN: u64 = 120;
    const BATCH: usize = 40;
    let store = store();
    let graph = unique_graph("edge-batch-taken-id");
    store.create_graph(&graph).expect("create graph");
    let ids = store
        .batch_create_nodes(
            &graph,
            (0..4)
                .map(|n| (vec!["Item".to_string()], props(&[("n", int(n))])))
                .collect(),
        )
        .expect("create the nodes");
    let taken = store
        .create_edge(
            &graph,
            ids[0],
            ids[1],
            "MINE".to_string(),
            props(&[("_sd2_eid", Value::Int(TAKEN as i64))]),
        )
        .expect("create an edge with an injected id");
    assert_eq!(taken.0, TAKEN);
    // In the race, the batch's INCRBY ran before that edge was written, so the
    // injected ID left the sequence where the batch had moved it. Putting the
    // sequence back below the taken ID gives the batch the same range.
    let prefix = key_prefix();
    let mut conn = redis_conn();
    redis::cmd("SET")
        .arg(format!("{prefix}G:{{{graph}}}:edge_seq"))
        .arg(RESERVED_AFTER)
        .query::<()>(&mut *conn)
        .expect("put the edge sequence back");

    let result = store.batch_create_edges(
        &graph,
        (0..BATCH)
            .map(|_| (ids[2], ids[3], "THEIRS".to_string(), props(&[])))
            .collect(),
    );
    assert!(
        matches!(
            result,
            Err(cypher_core::error::StorageError::ConstraintViolation { .. })
        ),
        "a batch whose range holds a taken edge ID must fail, not overwrite it: {result:?}"
    );
    let (src, dst, rel_type): (String, String, String) = redis::cmd("HMGET")
        .arg(format!("{prefix}G:{{{graph}}}:edge:{TAKEN}"))
        .arg("src")
        .arg("dst")
        .arg("rel_type")
        .query(&mut *conn)
        .expect("read the taken edge");
    assert_eq!(
        (src, dst, rel_type),
        (
            ids[0].0.to_string(),
            ids[1].0.to_string(),
            "MINE".to_string()
        ),
        "the edge with the taken ID was overwritten by the batch"
    );
    store.delete_graph(&graph).expect("delete graph");
}

/// The members of the property-index manifest that belong to one index.
fn index_keys(conn: &mut dyn redis::ConnectionLike, graph: &str, spec: &str) -> Vec<String> {
    let prefix = format!("{}G:{{{graph}}}:propidx:{spec}\0", key_prefix());
    let manifest: Vec<String> = redis::cmd("SMEMBERS")
        .arg(format!("{}G:{{{graph}}}:_propidx", key_prefix()))
        .query(conn)
        .expect("read the index manifest");
    manifest
        .into_iter()
        .filter(|key| key.starts_with(&prefix))
        .collect()
}

/// Whether an index entry's key is still in the store.
fn index_entry_exists(
    conn: &mut dyn redis::ConnectionLike,
    graph: &str,
    spec: &str,
    value: &str,
) -> bool {
    let exists: i64 = redis::cmd("EXISTS")
        .arg(format!(
            "{}G:{{{graph}}}:propidx:{spec}\0{value}",
            key_prefix()
        ))
        .query(conn)
        .expect("check an index entry");
    exists == 1
}

/// Takes an index out of the registry as `drop_index`'s first step does, so
/// the writes that follow no longer keep it.
fn unregister_index(conn: &mut dyn redis::ConnectionLike, graph: &str, spec: &str) {
    redis::cmd("SREM")
        .arg(format!("{}G:{{{graph}}}:indexes", key_prefix()))
        .arg(spec)
        .query::<()>(conn)
        .expect("unregister the index");
}

/// A node that changes its indexed value or is deleted between `drop_index`'s
/// first step and its clean-up leaves none of the index's entries behind, and
/// the same index made again lists only what the nodes hold.
#[test]
#[ignore = "requires a running Redis at GQL_REDIS_URL or REDIS_URL"]
fn an_index_dropped_while_its_nodes_change_leaves_no_entry_behind() {
    const SPEC: &str = "Item\0owner";
    let store = store();
    let graph = unique_graph("drop-index-during-writes");
    store.create_graph(&graph).expect("create graph");
    store
        .create_index(&graph, "Item", "owner")
        .expect("create index");
    let moved = store
        .create_node(
            &graph,
            vec!["Item".to_string()],
            props(&[("owner", int(3))]),
        )
        .expect("create a node");
    let gone = store
        .create_node(
            &graph,
            vec!["Item".to_string()],
            props(&[("owner", int(5))]),
        )
        .expect("create a node");

    let mut conn = redis_conn();
    unregister_index(&mut *conn, &graph, SPEC);
    store
        .set_node_properties(&graph, moved, props(&[("owner", int(4))]))
        .expect("change the indexed value");
    store
        .delete_node(&graph, gone, true)
        .expect("delete a node");
    store
        .drop_index(&graph, "Item", "owner")
        .expect("drop index");

    assert_eq!(
        index_keys(&mut *conn, &graph, SPEC),
        Vec::<String>::new(),
        "the dropped index still has entries in the manifest"
    );
    for value in ["i:3", "i:5"] {
        assert!(
            !index_entry_exists(&mut *conn, &graph, SPEC, value),
            "the dropped index still holds its entry for {value}"
        );
    }

    store
        .create_index(&graph, "Item", "owner")
        .expect("create the index again");
    for (value, expected) in [(3, vec![]), (5, vec![]), (4, vec![moved])] {
        let found = store
            .find_nodes_by_label_and_property(&graph, "Item", "owner", RangeQuery::Eq(&int(value)))
            .expect("index lookup");
        assert_eq!(found, expected, "the index made again, owner {value}");
    }
    store.delete_graph(&graph).expect("delete graph");
}

/// Making an index clears whatever a drop that stopped after its first step
/// left of it, so the new index lists only what the nodes hold.
#[test]
#[ignore = "requires a running Redis at GQL_REDIS_URL or REDIS_URL"]
fn an_index_made_again_clears_what_an_unfinished_drop_left() {
    const SPEC: &str = "Item\0owner";
    let store = store();
    let graph = unique_graph("index-after-unfinished-drop");
    store.create_graph(&graph).expect("create graph");
    store
        .create_index(&graph, "Item", "owner")
        .expect("create index");
    let moved = store
        .create_node(
            &graph,
            vec!["Item".to_string()],
            props(&[("owner", int(3))]),
        )
        .expect("create a node");

    let mut conn = redis_conn();
    unregister_index(&mut *conn, &graph, SPEC);
    store
        .set_node_properties(&graph, moved, props(&[("owner", int(4))]))
        .expect("change the indexed value");
    store
        .create_index(&graph, "Item", "owner")
        .expect("create the index again");

    assert!(
        !index_entry_exists(&mut *conn, &graph, SPEC, "i:3"),
        "the index made again still lists the node under its old value"
    );
    assert_eq!(
        index_keys(&mut *conn, &graph, SPEC),
        vec![format!("{}G:{{{graph}}}:propidx:{SPEC}\0i:4", key_prefix())],
        "the manifest of the index made again"
    );
    store.delete_graph(&graph).expect("delete graph");
}
