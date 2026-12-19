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
    let client = Client::open(redis_url().as_str()).expect("redis client");
    let mut conn = client.get_connection().expect("redis connection");
    let set: Option<String> = redis::cmd("SET")
        .arg(&lock_key)
        .arg("someone-else")
        .arg("NX")
        .arg("PX")
        .arg(30_000)
        .query(&mut conn)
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
        .query::<()>(&mut conn)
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
