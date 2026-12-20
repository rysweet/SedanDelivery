// writes/edges/batch.rs -- Batch edge creation for RedisGraphStore.

use indexmap::IndexMap;

use cypher_core::error::StorageError;
use cypher_core::serde_value::props_to_json;
use cypher_core::storage::{EdgeId, NodeId};
use cypher_core::types::Value;

use crate::connection::RedisConn;
use crate::keys::{
    encode_adj, key_edge, key_edge_seq, key_edges_set, key_in, key_node, key_out, key_reltype,
    key_reltype_names,
};
use crate::writes::commit::{commit_with_retry, Commit, Plan};
use crate::writes::helpers::{batch_pipeline_chunk_size, clean_fanout_props};
use crate::RedisGraphStore;

use super::validate_property_keys;

/// An edge of a batch, ready to write: its ID, ends, type and properties.
type PreparedEdge = (EdgeId, NodeId, NodeId, String, String);

impl RedisGraphStore {
    /// Fails with `NodeNotFound` when an end node of `chunk` no longer
    /// exists, and with `ConstraintViolation` when one of its edge IDs is
    /// taken.
    fn ensure_edge_chunk_can_apply(
        &self,
        conn: &mut RedisConn,
        graph: &str,
        chunk: &[PreparedEdge],
    ) -> Result<(), StorageError> {
        let mut nodes: Vec<NodeId> = chunk
            .iter()
            .flat_map(|(_, src, dst, _, _)| [*src, *dst])
            .collect();
        nodes.sort_unstable();
        nodes.dedup();
        let mut pipe = conn.pipeline();
        for node in &nodes {
            pipe.cmd("EXISTS").key(self.kp(key_node(graph, node.0)));
        }
        for (eid, _, _, _, _) in chunk {
            pipe.cmd("EXISTS").key(self.kp(key_edge(graph, eid.0)));
        }
        let found: Vec<i64> = pipe.query(conn).map_err(crate::backend_storage_error)?;
        let (node_found, edge_found) = found.split_at(nodes.len());
        if let Some((node, _)) = nodes.iter().zip(node_found).find(|(_, n)| **n == 0) {
            return Err(StorageError::NodeNotFound { id: node.0 });
        }
        if let Some(((eid, ..), _)) = chunk.iter().zip(edge_found).find(|(_, n)| **n > 0) {
            return Err(StorageError::ConstraintViolation {
                msg: format!("edge id collision on id {}", eid.0),
            });
        }
        Ok(())
    }

    /// Batch-create multiple edges in guarded chunks.
    ///
    /// Verifies up front that every src and dst node exists, reserves a
    /// contiguous block of edge IDs with one guarded INCRBY, then writes the
    /// edges in chunks: each chunk (edge hashes, reltype indexes, adjacency
    /// sets and the all-edges set) is one guarded commit that applies only
    /// while every end node it links still exists.
    ///
    /// Returns the newly created `EdgeId`s in the same order as the input.
    pub fn batch_create_edges(
        &self,
        graph: &str,
        edges: Vec<(NodeId, NodeId, String, IndexMap<String, Value>)>,
    ) -> Result<Vec<EdgeId>, StorageError> {
        if edges.is_empty() {
            return Ok(Vec::new());
        }
        // All-or-nothing fallback: if any edge carries an injected `_sd2_eid`,
        // the entire batch falls back to single-item creation so each edge can
        // claim its injected ID via the sequential create_edge_impl path.
        if edges
            .iter()
            .any(|(_, _, _, properties)| properties.contains_key("_sd2_eid"))
        {
            let mut created = Vec::with_capacity(edges.len());
            for (src, dst, rel_type, properties) in edges {
                created.push(self.create_edge_impl(graph, src, dst, rel_type, properties)?);
            }
            return Ok(created);
        }
        for (_, _, _, properties) in &edges {
            validate_property_keys(properties)?;
        }
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;

        let mut unique_node_ids: std::collections::HashSet<u64> = std::collections::HashSet::new();
        for (src, dst, _, _) in &edges {
            unique_node_ids.insert(src.0);
            unique_node_ids.insert(dst.0);
        }
        let mut unique_node_ids: Vec<NodeId> = unique_node_ids.into_iter().map(NodeId).collect();
        unique_node_ids.sort_unstable();
        let validation_chunk_size = batch_pipeline_chunk_size().min(250);
        for chunk in unique_node_ids.chunks(validation_chunk_size) {
            let nodes = self.read_nodes_batch(&mut conn, graph, chunk)?;
            if let Some((missing_index, _)) =
                nodes.iter().enumerate().find(|(_, node)| node.is_none())
            {
                return Err(StorageError::NodeNotFound {
                    id: chunk[missing_index].0,
                });
            }
        }

        let count = i64::try_from(edges.len()).map_err(|_| {
            crate::record_backend_error();
            StorageError::Backend {
                msg: format!(
                    "batch size {} exceeds i64::MAX, cannot allocate IDs",
                    edges.len()
                ),
            }
        })?;

        // One guarded INCRBY reserves the whole range of IDs.
        let end_id = self.allocate_ids(&mut conn, graph, &self.kp(key_edge_seq(graph)), count)?;
        let start_id = (end_id - count + 1) as u64;

        let mut created_ids: Vec<EdgeId> = Vec::with_capacity(edges.len());
        let chunk_size = batch_pipeline_chunk_size();
        let prepared: Vec<PreparedEdge> = edges
            .into_iter()
            .enumerate()
            .map(|(i, (src, dst, rel_type, properties))| {
                let props_json = props_to_json(&clean_fanout_props(properties))?;
                Ok((EdgeId(start_id + i as u64), src, dst, rel_type, props_json))
            })
            .collect::<Result<_, StorageError>>()?;

        // Each chunk is one guarded commit that holds only while every
        // endpoint it links still exists and none of its edge IDs is taken.
        for chunk in prepared.chunks(chunk_size) {
            let mut attempts = 0;
            commit_with_retry(&mut conn, |conn| {
                attempts += 1;
                if attempts > 1 {
                    // A guard failed. If an end node is gone or an edge ID
                    // is taken, the same commit can never apply: fail instead.
                    self.ensure_edge_chunk_can_apply(conn, graph, chunk)?;
                }
                let mut commit = Commit::new();
                self.guard_entity_write(conn.as_mut(), graph, &mut commit, false)?;
                for (eid, src, dst, rel_type, props_json) in chunk {
                    let id_str = eid.0.to_string();
                    commit.exists(&self.kp(key_node(graph, src.0)), true);
                    commit.exists(&self.kp(key_node(graph, dst.0)), true);
                    // The ID was reserved, not written: another writer can
                    // put an edge with an injected `_sd2_eid` there first.
                    commit.exists(&self.kp(key_edge(graph, eid.0)), false);
                    commit.sadd(&self.kp(key_reltype_names(graph)), [rel_type.clone()]);
                    commit.sadd(&self.kp(key_edges_set(graph)), [id_str.clone()]);
                    commit.sadd(&self.kp(key_reltype(graph, rel_type)), [id_str]);
                    commit.sadd(
                        &self.kp(key_out(graph, src.0)),
                        [encode_adj(*eid, *dst, rel_type)],
                    );
                    commit.sadd(
                        &self.kp(key_in(graph, dst.0)),
                        [encode_adj(*eid, *src, rel_type)],
                    );
                    let (src_str, dst_str) = (src.0.to_string(), dst.0.to_string());
                    commit.hset(
                        &self.kp(key_edge(graph, eid.0)),
                        &[
                            ("src", src_str.as_str()),
                            ("dst", dst_str.as_str()),
                            ("rel_type", rel_type.as_str()),
                            ("props", props_json.as_str()),
                        ],
                    );
                }
                Ok(Plan::Commit(commit, ()))
            })?;
            created_ids.extend(chunk.iter().map(|(eid, ..)| *eid));
        }

        Ok(created_ids)
    }
}
