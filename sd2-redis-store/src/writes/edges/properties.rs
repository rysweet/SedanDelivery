// writes/edges/properties.rs -- Edge property mutations (SET / REPLACE / REMOVE).

use indexmap::IndexMap;

use cypher_core::error::StorageError;
use cypher_core::serde_value::props_to_json;
use cypher_core::storage::EdgeId;
use cypher_core::types::Value;

use crate::keys::key_edge;
use crate::validation::validate_property_key;
use crate::writes::commit::{commit_with_retry, Commit, Plan};
use crate::RedisGraphStore;

use super::validate_property_keys;

impl RedisGraphStore {
    /// Rewrites the properties of edge `id` as `update` makes them from the
    /// current ones, in one guarded commit that holds only while the edge's
    /// properties are still as read.
    fn update_edge_properties<F>(
        &self,
        graph: &str,
        id: EdgeId,
        update: F,
    ) -> Result<(), StorageError>
    where
        F: Fn(IndexMap<String, Value>) -> IndexMap<String, Value>,
    {
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;
        let edge_key = self.kp(key_edge(graph, id.0));
        commit_with_retry(&mut conn, |conn| {
            let (edge, stored_props) = self
                .read_edge_stored(conn.as_mut(), graph, id.0)?
                .ok_or(StorageError::EdgeNotFound { id: id.0 })?;
            let props_json = props_to_json(&update(edge.properties))?;
            let mut commit = Commit::new();
            self.guard_entity_write(conn.as_mut(), graph, &mut commit, false)?;
            commit.field_is(&edge_key, "props", Some(&stored_props));
            commit.hset(&edge_key, &[("props", props_json.as_str())]);
            Ok(Plan::Commit(commit, ()))
        })
    }

    /// Merge additional properties into an existing edge (SET semantics).
    pub(crate) fn set_edge_properties_impl(
        &self,
        graph: &str,
        id: EdgeId,
        properties: IndexMap<String, Value>,
    ) -> Result<(), StorageError> {
        validate_property_keys(&properties)?;
        self.update_edge_properties(graph, id, |mut merged| {
            merged.extend(properties.clone());
            merged
        })
    }

    /// Replace all properties on an existing edge (REPLACE semantics).
    pub(crate) fn replace_edge_properties_impl(
        &self,
        graph: &str,
        id: EdgeId,
        properties: IndexMap<String, Value>,
    ) -> Result<(), StorageError> {
        validate_property_keys(&properties)?;
        self.update_edge_properties(graph, id, |_| properties.clone())
    }

    /// Remove a single property key from an edge.
    pub(crate) fn remove_edge_property_impl(
        &self,
        graph: &str,
        id: EdgeId,
        key: &str,
    ) -> Result<(), StorageError> {
        validate_property_key(key)?;
        self.update_edge_properties(graph, id, |mut props| {
            props.shift_remove(key);
            props
        })
    }
}
