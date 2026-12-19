// writes/nodes/labels.rs -- Node label mutations (add / remove).

use cypher_core::error::StorageError;
use cypher_core::storage::NodeId;

use crate::keys::{key_label, key_label_names, key_node};
use crate::writes::commit::{commit_with_retry, Commit, Plan};
use crate::RedisGraphStore;

use super::validate_labels;

impl RedisGraphStore {
    /// Add labels to an existing node.
    ///
    /// The label registry, the label-index sets, the node's `labels` field
    /// and the property-index entries the new labels bring change in one
    /// guarded commit, which holds only while the node is still as read.
    pub(crate) fn add_node_labels_impl(
        &self,
        graph: &str,
        id: NodeId,
        labels: &[String],
    ) -> Result<(), StorageError> {
        validate_labels(labels)?;
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;
        let node_key = self.kp(key_node(graph, id.0));
        commit_with_retry(&mut conn, |conn| {
            let stored = self
                .read_node_stored(conn.as_mut(), graph, id.0)?
                .ok_or(StorageError::NodeNotFound { id: id.0 })?;
            let node = &stored.node;
            let mut existing: std::collections::HashSet<String> =
                node.labels.iter().cloned().collect();
            let added_labels: Vec<String> = labels
                .iter()
                .filter(|label| existing.insert((*label).clone()))
                .cloned()
                .collect();
            if added_labels.is_empty() {
                return Ok(Plan::Done(()));
            }
            let mut new_labels: Vec<String> = existing.into_iter().collect();
            new_labels.sort();
            let labels_json = serde_json::to_string(&new_labels)
                .map_err(|e| StorageError::Serialization { msg: e.to_string() })?;

            let mut commit = Commit::new();
            let indexes = self.guard_entity_write(conn.as_mut(), graph, &mut commit, true)?;
            stored.guard(&mut commit, &node_key);
            commit.sadd(
                &self.kp(key_label_names(graph)),
                added_labels.iter().cloned(),
            );
            for label in &added_labels {
                commit.sadd(&self.kp(key_label(graph, label)), [id.0.to_string()]);
            }
            commit.hset(&node_key, &[("labels", labels_json.as_str())]);
            self.index_changes(
                &mut commit,
                graph,
                &indexes,
                id.0,
                &added_labels,
                &node.properties,
                true,
            );
            Ok(Plan::Commit(commit, ()))
        })
    }

    /// Remove labels from an existing node, with the property-index entries
    /// those labels carried, in one guarded commit.
    pub(crate) fn remove_node_labels_impl(
        &self,
        graph: &str,
        id: NodeId,
        labels: &[String],
    ) -> Result<(), StorageError> {
        validate_labels(labels)?;
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;
        let node_key = self.kp(key_node(graph, id.0));
        commit_with_retry(&mut conn, |conn| {
            let stored = self
                .read_node_stored(conn.as_mut(), graph, id.0)?
                .ok_or(StorageError::NodeNotFound { id: id.0 })?;
            let node = &stored.node;
            let to_remove: std::collections::HashSet<&String> = labels.iter().collect();
            let removed_labels: Vec<String> = node
                .labels
                .iter()
                .filter(|label| to_remove.contains(label))
                .cloned()
                .collect();
            if removed_labels.is_empty() {
                return Ok(Plan::Done(()));
            }
            let new_labels: Vec<String> = node
                .labels
                .iter()
                .filter(|label| !to_remove.contains(label))
                .cloned()
                .collect();
            let labels_json = serde_json::to_string(&new_labels)
                .map_err(|e| StorageError::Serialization { msg: e.to_string() })?;

            let mut commit = Commit::new();
            let indexes = self.guard_entity_write(conn.as_mut(), graph, &mut commit, true)?;
            stored.guard(&mut commit, &node_key);
            self.index_changes(
                &mut commit,
                graph,
                &indexes,
                id.0,
                &removed_labels,
                &node.properties,
                false,
            );
            for label in &removed_labels {
                commit.srem(&self.kp(key_label(graph, label)), [id.0.to_string()]);
            }
            commit.hset(&node_key, &[("labels", labels_json.as_str())]);
            Ok(Plan::Commit(commit, ()))
        })
    }
}
