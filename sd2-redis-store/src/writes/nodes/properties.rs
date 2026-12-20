// writes/nodes/properties.rs -- Node property mutations (SET / REPLACE / REMOVE).

use indexmap::IndexMap;

use cypher_core::error::StorageError;
use cypher_core::serde_value::props_to_json;
use cypher_core::storage::NodeId;
use cypher_core::types::Value;

use crate::keys::key_node;
use crate::validation::validate_property_key;
use crate::writes::commit::{commit_with_retry, Commit, Plan};
use crate::RedisGraphStore;

use super::validate_property_keys;

impl RedisGraphStore {
    /// Rewrites the properties of node `id` as `update` makes them from the
    /// current ones, in one guarded commit: the old index entries go, the
    /// new properties and their index entries come. The commit holds only
    /// while the node's labels and properties are still as read, so a
    /// concurrent update is never overwritten; it is read again instead.
    fn update_node_properties<F>(
        &self,
        graph: &str,
        id: NodeId,
        update: F,
    ) -> Result<(), StorageError>
    where
        F: Fn(IndexMap<String, Value>) -> IndexMap<String, Value>,
    {
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;
        let node_key = self.kp(key_node(graph, id.0));
        commit_with_retry(&mut conn, |conn| {
            let stored = self
                .read_node_stored(conn.as_mut(), graph, id.0)?
                .ok_or(StorageError::NodeNotFound { id: id.0 })?;
            let mut commit = Commit::new();
            let indexes = self.guard_entity_write(conn.as_mut(), graph, &mut commit, true)?;
            stored.guard(&mut commit, &node_key);
            let node = &stored.node;
            let updated = update(node.properties.clone());
            let props_json = props_to_json(&updated)?;
            self.index_changes(
                &mut commit,
                graph,
                &indexes,
                id.0,
                &node.labels,
                &node.properties,
                false,
            );
            commit.hset(&node_key, &[("props", props_json.as_str())]);
            self.index_changes(
                &mut commit,
                graph,
                &indexes,
                id.0,
                &node.labels,
                &updated,
                true,
            );
            Ok(Plan::Commit(commit, ()))
        })
    }

    /// Merge additional properties into an existing node (SET semantics).
    pub(crate) fn set_node_properties_impl(
        &self,
        graph: &str,
        id: NodeId,
        properties: IndexMap<String, Value>,
    ) -> Result<(), StorageError> {
        validate_property_keys(&properties)?;
        self.update_node_properties(graph, id, |mut merged| {
            merged.extend(properties.clone());
            merged
        })
    }

    /// Replace all properties on an existing node (REPLACE semantics).
    ///
    /// Unlike `set_node_properties_impl`, this discards all existing properties
    /// and replaces them entirely with the provided map.
    pub(crate) fn replace_node_properties_impl(
        &self,
        graph: &str,
        id: NodeId,
        properties: IndexMap<String, Value>,
    ) -> Result<(), StorageError> {
        validate_property_keys(&properties)?;
        self.update_node_properties(graph, id, |_| properties.clone())
    }

    /// Remove a single property key from a node.
    pub(crate) fn remove_node_property_impl(
        &self,
        graph: &str,
        id: NodeId,
        key: &str,
    ) -> Result<(), StorageError> {
        validate_property_key(key)?;
        self.update_node_properties(graph, id, |mut props| {
            props.shift_remove(key);
            props
        })
    }
}
