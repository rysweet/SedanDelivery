// writes/edges/delete.rs -- Single-edge delete.

use cypher_core::error::StorageError;
use cypher_core::storage::EdgeId;

use crate::keys::{encode_adj, key_edge, key_edges_set, key_in, key_out, key_reltype};
use crate::writes::commit::{commit_with_retry, Commit, Plan};
use crate::RedisGraphStore;

impl RedisGraphStore {
    /// Delete one edge: its hash, its set memberships and both adjacency
    /// entries, in one guarded commit that holds only while the edge exists.
    pub(crate) fn delete_edge_impl(&self, graph: &str, id: EdgeId) -> Result<(), StorageError> {
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;
        let edge_key = self.kp(key_edge(graph, id.0));
        commit_with_retry(&mut conn, |conn| {
            let edge = self
                .read_edge(conn.as_mut(), graph, id.0)?
                .ok_or(StorageError::EdgeNotFound { id: id.0 })?;
            let mut commit = Commit::new();
            self.guard_entity_write(conn.as_mut(), graph, &mut commit, false)?;
            commit.exists(&edge_key, true);
            let id_str = id.0.to_string();
            commit.srem(
                &self.kp(key_reltype(graph, &edge.rel_type)),
                [id_str.clone()],
            );
            commit.srem(&self.kp(key_edges_set(graph)), [id_str]);
            commit.srem(
                &self.kp(key_out(graph, edge.src.0)),
                [encode_adj(id, edge.dst, &edge.rel_type)],
            );
            commit.srem(
                &self.kp(key_in(graph, edge.dst.0)),
                [encode_adj(id, edge.src, &edge.rel_type)],
            );
            commit.del(&edge_key);
            Ok(Plan::Commit(commit, ()))
        })
    }
}
