// writes/edges/create.rs -- Single-edge creation for RedisGraphStore.

use indexmap::IndexMap;

use cypher_core::error::StorageError;
use cypher_core::serde_value::props_to_json;
use cypher_core::storage::{EdgeId, NodeId};
use cypher_core::types::Value;

use crate::keys::{
    encode_adj, key_edge, key_edge_seq, key_edges_set, key_in, key_node, key_out, key_reltype,
    key_reltype_names,
};
use crate::writes::commit::{commit_with_retry, Commit, Plan};
use crate::writes::helpers::{clean_fanout_props, extract_injected_id, raise_sequence_floor};
use crate::RedisGraphStore;

use super::validate_property_keys;

impl RedisGraphStore {
    /// Create one edge.
    ///
    /// The edge hash, the all-edges and relationship-type sets, the type
    /// registry and both adjacency entries are one guarded commit, which
    /// holds only while both endpoints exist, the edge id is free and the
    /// graph is not being deleted. An endpoint deleted meanwhile therefore
    /// fails the create with `NodeNotFound` instead of leaving a dangling
    /// edge. No graph lock is taken.
    pub(crate) fn create_edge_impl(
        &self,
        graph: &str,
        src: NodeId,
        dst: NodeId,
        rel_type: String,
        properties: IndexMap<String, Value>,
    ) -> Result<EdgeId, StorageError> {
        validate_property_keys(&properties)?;
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;

        let injected = extract_injected_id(&properties, "_sd2_eid")?;
        let clean_props = clean_fanout_props(properties);
        let props_json = props_to_json(&clean_props)?;
        let src_key = self.kp(key_node(graph, src.0));
        let dst_key = self.kp(key_node(graph, dst.0));
        for (key, node) in [(&src_key, src), (&dst_key, dst)] {
            let exists: i64 = redis::cmd("EXISTS")
                .arg(key)
                .query(conn.as_mut())
                .map_err(crate::backend_storage_error)?;
            if exists == 0 {
                return Err(StorageError::NodeNotFound { id: node.0 });
            }
        }

        // The counter hands out each id once, so a retried commit keeps its id.
        let id = match injected {
            Some(id) => id,
            None => self.allocate_ids(&mut conn, graph, &self.kp(key_edge_seq(graph)), 1)? as u64,
        };
        let edge_key = self.kp(key_edge(graph, id));
        let id_str = id.to_string();
        let src_str = src.0.to_string();
        let dst_str = dst.0.to_string();
        let out_member = encode_adj(EdgeId(id), dst, &rel_type);
        let in_member = encode_adj(EdgeId(id), src, &rel_type);

        commit_with_retry(&mut conn, |conn| {
            for (key, node) in [(&src_key, src), (&dst_key, dst)] {
                let exists: i64 = redis::cmd("EXISTS")
                    .arg(key)
                    .query(conn.as_mut())
                    .map_err(crate::backend_storage_error)?;
                if exists == 0 {
                    return Err(StorageError::NodeNotFound { id: node.0 });
                }
            }
            let mut commit = Commit::new();
            self.guard_entity_write(conn.as_mut(), graph, &mut commit, false)?;
            commit.exists(&src_key, true);
            commit.exists(&dst_key, true);
            // Checked on every attempt: a commit whose edge key is taken
            // can never apply, so it must fail rather than retry.
            let exists: i64 = redis::cmd("EXISTS")
                .arg(&edge_key)
                .query(conn.as_mut())
                .map_err(crate::backend_storage_error)?;
            if exists > 0 {
                let kind = if injected.is_some() {
                    "injected id"
                } else {
                    "id"
                };
                return Err(StorageError::ConstraintViolation {
                    msg: format!("edge id collision on {kind} {id}"),
                });
            }
            if injected.is_some() {
                raise_sequence_floor(&mut commit, &self.kp(key_edge_seq(graph)), id)?;
            }
            commit.exists(&edge_key, false);
            commit.sadd(&self.kp(key_reltype_names(graph)), [rel_type.clone()]);
            commit.sadd(&self.kp(key_edges_set(graph)), [id_str.clone()]);
            commit.sadd(&self.kp(key_reltype(graph, &rel_type)), [id_str.clone()]);
            commit.sadd(&self.kp(key_out(graph, src.0)), [out_member.clone()]);
            commit.sadd(&self.kp(key_in(graph, dst.0)), [in_member.clone()]);
            commit.hset(
                &edge_key,
                &[
                    ("src", src_str.as_str()),
                    ("dst", dst_str.as_str()),
                    ("rel_type", rel_type.as_str()),
                    ("props", props_json.as_str()),
                ],
            );
            Ok(Plan::Commit(commit, EdgeId(id)))
        })
    }
}
