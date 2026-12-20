// writes/nodes/delete.rs -- Single-node delete with optional DETACH semantics.

use std::collections::HashSet;

use cypher_core::error::StorageError;
use cypher_core::storage::{EdgeId, NodeId};

use crate::keys::{
    decode_adj, encode_adj, key_edge, key_edges_set, key_in, key_label, key_node, key_nodes_set,
    key_out, key_reltype,
};
use crate::reads::{smembers_or_scan, smembers_threshold};
use crate::writes::commit::{commit_with_retry, Commit, Plan};
use crate::RedisGraphStore;

use super::{insert_detach_edge_id_with_limit, max_detach_delete_edges};

impl RedisGraphStore {
    /// Delete a node, and with `detach` every edge at it, in one guarded
    /// commit.
    ///
    /// The commit holds only while the node and both of its adjacency sets
    /// are still as read, so an edge added or removed at the node meanwhile
    /// makes the delete read again rather than leave an edge to a missing
    /// node. Without `detach`, a node that has edges is refused.
    pub(crate) fn delete_node_impl(
        &self,
        graph: &str,
        id: NodeId,
        detach: bool,
    ) -> Result<(), StorageError> {
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;
        let node_key = self.kp(key_node(graph, id.0));
        let out_key = self.kp(key_out(graph, id.0));
        let in_key = self.kp(key_in(graph, id.0));
        commit_with_retry(&mut conn, |conn| {
            let stored = self
                .read_node_stored(conn.as_mut(), graph, id.0)?
                .ok_or(StorageError::NodeNotFound { id: id.0 })?;
            let mut out_members = smembers_or_scan(conn.as_mut(), &out_key, smembers_threshold())?;
            let mut in_members = smembers_or_scan(conn.as_mut(), &in_key, smembers_threshold())?;
            if !detach && (!out_members.is_empty() || !in_members.is_empty()) {
                crate::record_backend_error();
                return Err(StorageError::Backend {
                    msg: format!("node {} has relationships; use DETACH DELETE", id.0),
                });
            }
            out_members.sort();
            out_members.dedup();
            in_members.sort();
            in_members.dedup();

            let mut commit = Commit::new();
            let indexes = self.guard_entity_write(conn.as_mut(), graph, &mut commit, true)?;
            stored.guard(&mut commit, &node_key);
            commit.set_is(&out_key, &out_members);
            commit.set_is(&in_key, &in_members);

            let limit = max_detach_delete_edges();
            let mut edge_ids: HashSet<EdgeId> = HashSet::new();
            for member in out_members.iter().chain(in_members.iter()) {
                if let Some(adj) = decode_adj(member) {
                    insert_detach_edge_id_with_limit(id, &mut edge_ids, adj.edge_id, limit)?;
                }
            }
            let mut edge_ids: Vec<EdgeId> = edge_ids.into_iter().collect();
            edge_ids.sort_unstable();
            if !edge_ids.is_empty() {
                let mut pipe = conn.pipeline();
                for eid in &edge_ids {
                    pipe.cmd("HMGET")
                        .arg(self.kp(key_edge(graph, eid.0)))
                        .arg("src")
                        .arg("dst")
                        .arg("rel_type");
                }
                let rows: Vec<Vec<Option<String>>> =
                    pipe.query(conn).map_err(crate::backend_storage_error)?;
                for (eid, row) in edge_ids.iter().zip(rows) {
                    let (Some(Some(src)), Some(Some(dst)), Some(Some(rel_type))) =
                        (row.first(), row.get(1), row.get(2))
                    else {
                        return Err(StorageError::EdgeNotFound { id: eid.0 });
                    };
                    let parse = |text: &str| {
                        text.parse::<u64>()
                            .map(NodeId)
                            .map_err(|_| StorageError::Serialization {
                                msg: format!("bad endpoint id on edge {}", eid.0),
                            })
                    };
                    let (src, dst) = (parse(src)?, parse(dst)?);
                    let eid_str = eid.0.to_string();
                    commit.srem(&self.kp(key_reltype(graph, rel_type)), [eid_str.clone()]);
                    commit.srem(&self.kp(key_edges_set(graph)), [eid_str]);
                    commit.srem(
                        &self.kp(key_out(graph, src.0)),
                        [encode_adj(*eid, dst, rel_type)],
                    );
                    commit.srem(
                        &self.kp(key_in(graph, dst.0)),
                        [encode_adj(*eid, src, rel_type)],
                    );
                    commit.del(&self.kp(key_edge(graph, eid.0)));
                }
            }

            let node = &stored.node;
            self.index_changes(
                &mut commit,
                graph,
                &indexes,
                id.0,
                &node.labels,
                &node.properties,
                false,
            );
            for label in &node.labels {
                commit.srem(&self.kp(key_label(graph, label)), [id.0.to_string()]);
            }
            commit.srem(&self.kp(key_nodes_set(graph)), [id.0.to_string()]);
            commit.del(&out_key);
            commit.del(&in_key);
            commit.del(&node_key);
            Ok(Plan::Commit(commit, ()))
        })
    }
}
