// writes/nodes/create.rs -- Single-node creation for RedisGraphStore.

use indexmap::IndexMap;

use cypher_core::error::StorageError;
use cypher_core::serde_value::props_to_json;
use cypher_core::storage::NodeId;
use cypher_core::types::Value;

use crate::keys::{key_label, key_label_names, key_node, key_node_seq, key_nodes_set};
use crate::writes::commit::{commit_with_retry, Commit, Plan};
use crate::writes::helpers::{clean_fanout_props, extract_injected_id, raise_sequence_floor};
use crate::RedisGraphStore;

use super::{validate_labels, validate_property_keys};

impl RedisGraphStore {
    /// Create a single node in the given graph.
    ///
    /// Every Redis change for this node (all-nodes membership, label
    /// registry and label-index membership, the node hash and its
    /// property-index entries) is one guarded commit (see `writes::commit`).
    /// The commit holds only while the graph is unchanged and not being
    /// deleted, the property indexes are the ones read, and the node id is
    /// still free; otherwise it is computed again. No graph lock is taken.
    pub(crate) fn create_node_impl(
        &self,
        graph: &str,
        labels: Vec<String>,
        properties: IndexMap<String, Value>,
    ) -> Result<NodeId, StorageError> {
        validate_labels(&labels)?;
        validate_property_keys(&properties)?;
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;

        let injected = extract_injected_id(&properties, "_sd2_id")?;
        let clean_props = clean_fanout_props(properties);
        let labels_json = serde_json::to_string(&labels)
            .map_err(|e| StorageError::Serialization { msg: e.to_string() })?;
        let props_json = props_to_json(&clean_props)?;

        // The counter hands out each id once, so a retried commit keeps its id.
        let id = match injected {
            Some(id) => id,
            None => self.allocate_ids(&mut conn, graph, &self.kp(key_node_seq(graph)), 1)? as u64,
        };
        let node_key = self.kp(key_node(graph, id));
        let id_str = id.to_string();

        commit_with_retry(&mut conn, |conn| {
            let mut commit = Commit::new();
            let indexes = self.guard_entity_write(conn.as_mut(), graph, &mut commit, true)?;
            // Checked on every attempt: a commit whose node key is taken
            // can never apply, so it must fail rather than retry.
            let exists: i64 = redis::cmd("EXISTS")
                .arg(&node_key)
                .query(conn.as_mut())
                .map_err(crate::backend_storage_error)?;
            if exists > 0 {
                let kind = if injected.is_some() {
                    "injected id"
                } else {
                    "id"
                };
                return Err(StorageError::ConstraintViolation {
                    msg: format!("node id collision on {kind} {id}"),
                });
            }
            if injected.is_some() {
                raise_sequence_floor(&mut commit, &self.kp(key_node_seq(graph)), id)?;
            }
            commit.exists(&node_key, false);
            if !labels.is_empty() {
                commit.sadd(&self.kp(key_label_names(graph)), labels.iter().cloned());
            }
            commit.sadd(&self.kp(key_nodes_set(graph)), [id_str.clone()]);
            for label in &labels {
                commit.sadd(&self.kp(key_label(graph, label)), [id_str.clone()]);
            }
            commit.hset(
                &node_key,
                &[
                    ("labels", labels_json.as_str()),
                    ("props", props_json.as_str()),
                ],
            );
            self.index_changes(
                &mut commit,
                graph,
                &indexes,
                id,
                &labels,
                &clean_props,
                true,
            );
            Ok(Plan::Commit(commit, NodeId(id)))
        })
    }
}
