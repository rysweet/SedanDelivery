// Distributed write-lock and registry keys.

/// Distributed write-lock key for a graph.  Used with CAS-release Lua to
/// coordinate concurrent write operations on the same graph.
pub(crate) fn key_graph_lock(g: &str) -> String {
    format!("G:{{{g}}}:write_lock")
}

/// Monotonic per-graph fence counter for the graph write lock.  Bumped every
/// time the graph lock is acquired (including after TTL-driven reacquire).
/// Stored next to the lock key (same `{g}` hash tag → same cluster slot) so
/// acquire + INCR can be performed in a single Lua script.
///
/// The graph lock is taken only by graph-level operations (create and delete
/// graph, create and drop index, metadata repair); entity writes commit as
/// guarded steps without it (see `writes::commit`).
pub(crate) fn key_graph_lock_fence(g: &str) -> String {
    format!("G:{{{g}}}:write_lock_fence")
}

/// Registry key for graph names.  Uses a `__sd2_registry:` prefix that cannot
/// collide with per-graph data keys (which all start with `G:`).  The key has
/// no Redis Cluster hash tag, so it routes to its own slot; this is fine because
/// it's only accessed by standalone operations (SADD, SISMEMBER, SMEMBERS, SREM).
pub(crate) const KEY_GRAPHS: &str = "__sd2_registry:graphs";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_graphs_constant() {
        assert_eq!(KEY_GRAPHS, "__sd2_registry:graphs");
        // Must NOT start with "G:" to avoid collisions with per-graph data.
        assert!(!KEY_GRAPHS.starts_with("G:"));
    }
}
