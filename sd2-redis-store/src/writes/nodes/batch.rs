// writes/nodes/batch.rs -- Batch node creation in guarded chunks.

use std::collections::HashSet;

use indexmap::IndexMap;

use cypher_core::error::StorageError;
use cypher_core::serde_value::props_to_json;
use cypher_core::storage::NodeId;
use cypher_core::types::Value;

use crate::connection::RedisConn;
use crate::keys::{key_label, key_label_names, key_node, key_node_seq, key_nodes_set};
use crate::writes::commit::{commit_with_retry, Commit, Plan};
use crate::writes::helpers::{
    batch_pipeline_chunk_size, clean_fanout_props, ensure_key_absent, extract_injected_id,
    max_batch_size, raise_sequence_floor,
};
use crate::RedisGraphStore;

use super::{validate_labels, validate_property_keys};

impl RedisGraphStore {
    /// Fails with `ConstraintViolation` when the key of an automatically
    /// numbered node of `chunk` is already taken (injected IDs are checked
    /// on their own, with their own message).
    fn ensure_node_ids_free(
        &self,
        conn: &mut RedisConn,
        graph: &str,
        chunk: &[Prepared],
    ) -> Result<(), StorageError> {
        let auto: Vec<&Prepared> = chunk.iter().filter(|node| !node.injected).collect();
        if auto.is_empty() {
            return Ok(());
        }
        let mut pipe = conn.pipeline();
        for node in &auto {
            pipe.cmd("EXISTS").key(self.kp(key_node(graph, node.id)));
        }
        let found: Vec<i64> = pipe.query(conn).map_err(crate::backend_storage_error)?;
        match auto.iter().zip(found).find(|(_, exists)| *exists > 0) {
            Some((node, _)) => Err(StorageError::ConstraintViolation {
                msg: format!("node id collision on id {}", node.id),
            }),
            None => Ok(()),
        }
    }
}

/// A node of a batch, ready to write.
struct Prepared {
    id: u64,
    injected: bool,
    labels: Vec<String>,
    properties: IndexMap<String, Value>,
    labels_json: String,
    props_json: String,
}

impl RedisGraphStore {
    /// Batch-create multiple nodes.
    ///
    /// IDs are allocated with one INCRBY per logical batch. Each chunk of
    /// `batch_pipeline_chunk_size()` nodes is one guarded commit (see
    /// `writes::commit`) holding the node hashes, the all-nodes, label and
    /// label-registry sets and the property-index entries, so every node of
    /// a chunk becomes visible at once. No graph lock is taken.
    ///
    /// Injected IDs (`_sd2_id`) are checked for duplicates and existing
    /// nodes before the first chunk is written, and the node sequence is
    /// raised above them before any auto ID is allocated.
    pub fn batch_create_nodes(
        &self,
        graph: &str,
        nodes: Vec<(Vec<String>, IndexMap<String, Value>)>,
    ) -> Result<Vec<NodeId>, StorageError> {
        if nodes.is_empty() {
            return Ok(Vec::new());
        }
        for (labels, properties) in &nodes {
            validate_labels(labels)?;
            validate_property_keys(properties)?;
        }
        let nodes = nodes
            .into_iter()
            .map(|(labels, properties)| {
                let injected_id = extract_injected_id(&properties, "_sd2_id")?;
                Ok((labels, properties, injected_id))
            })
            .collect::<Result<Vec<_>, StorageError>>()?;
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;

        let mut seen_injected_ids = HashSet::new();
        let mut max_injected_id: Option<u64> = None;
        for (_, _, injected_id) in &nodes {
            let Some(injected_id) = *injected_id else {
                continue;
            };
            if !seen_injected_ids.insert(injected_id) {
                return Err(StorageError::ConstraintViolation {
                    msg: format!("duplicate injected node ID {injected_id} in batch_create_nodes"),
                });
            }
            ensure_key_absent(
                conn.as_mut(),
                &self.kp(key_node(graph, injected_id)),
                "node",
                injected_id,
            )?;
            max_injected_id =
                Some(max_injected_id.map_or(injected_id, |current| current.max(injected_id)));
        }
        if let Some(max_injected_id) = max_injected_id {
            commit_with_retry(&mut conn, |conn| {
                let mut commit = Commit::new();
                self.guard_entity_write(conn.as_mut(), graph, &mut commit, false)?;
                raise_sequence_floor(&mut commit, &self.kp(key_node_seq(graph)), max_injected_id)?;
                Ok(Plan::Commit(commit, ()))
            })?;
        }

        let logical_batch_size = max_batch_size();
        let chunk_size = batch_pipeline_chunk_size();
        let mut created_ids = Vec::with_capacity(nodes.len());
        let mut node_iter = nodes.into_iter();

        loop {
            let logical_batch: Vec<_> = node_iter.by_ref().take(logical_batch_size).collect();
            if logical_batch.is_empty() {
                break;
            }

            let auto_id_count = logical_batch
                .iter()
                .filter(|(_, _, injected_id)| injected_id.is_none())
                .count();
            let count = i64::try_from(auto_id_count).map_err(|_| {
                crate::record_backend_error();
                StorageError::Backend {
                    msg: format!(
                        "auto-ID batch size {} exceeds i64::MAX, cannot allocate IDs",
                        auto_id_count
                    ),
                }
            })?;

            // One guarded INCRBY reserves the whole range of automatic IDs.
            let mut next_auto_id = if count == 0 {
                None
            } else {
                let end_id =
                    self.allocate_ids(&mut conn, graph, &self.kp(key_node_seq(graph)), count)?;
                Some((end_id - count + 1) as u64)
            };

            let assigned_batch: Vec<_> = logical_batch
                .into_iter()
                .map(|(labels, properties, injected_id)| {
                    let id = match injected_id {
                        Some(id) => id,
                        None => {
                            let id = next_auto_id.expect(
                                "auto-ID cursor must exist when a batch entry lacks _sd2_id",
                            );
                            next_auto_id = Some(id + 1);
                            id
                        }
                    };
                    let properties = clean_fanout_props(properties);
                    let labels_json = serde_json::to_string(&labels)
                        .map_err(|e| StorageError::Serialization { msg: e.to_string() })?;
                    let props_json = props_to_json(&properties)?;
                    Ok(Prepared {
                        id,
                        injected: injected_id.is_some(),
                        labels,
                        properties,
                        labels_json,
                        props_json,
                    })
                })
                .collect::<Result<Vec<_>, StorageError>>()?;

            for chunk in assigned_batch.chunks(chunk_size) {
                let mut attempts = 0;
                commit_with_retry(&mut conn, |conn| {
                    attempts += 1;
                    if attempts > 1 {
                        // A guard failed. If it was a taken automatic ID, the
                        // same commit can never apply: fail instead.
                        self.ensure_node_ids_free(conn, graph, chunk)?;
                    }
                    let mut commit = Commit::new();
                    let indexes =
                        self.guard_entity_write(conn.as_mut(), graph, &mut commit, true)?;
                    let nodes_set_key = self.kp(key_nodes_set(graph));
                    let registry_key = self.kp(key_label_names(graph));
                    for node in chunk {
                        let node_key = self.kp(key_node(graph, node.id));
                        if node.injected {
                            ensure_key_absent(conn.as_mut(), &node_key, "node", node.id)?;
                        }
                        commit.exists(&node_key, false);
                        let id_str = node.id.to_string();
                        if !node.labels.is_empty() {
                            commit.sadd(&registry_key, node.labels.iter().cloned());
                        }
                        commit.sadd(&nodes_set_key, [id_str.clone()]);
                        for label in &node.labels {
                            commit.sadd(&self.kp(key_label(graph, label)), [id_str.clone()]);
                        }
                        commit.hset(
                            &node_key,
                            &[
                                ("labels", node.labels_json.as_str()),
                                ("props", node.props_json.as_str()),
                            ],
                        );
                        self.index_changes(
                            &mut commit,
                            graph,
                            &indexes,
                            node.id,
                            &node.labels,
                            &node.properties,
                            true,
                        );
                    }
                    Ok(Plan::Commit(commit, ()))
                })?;
                created_ids.extend(chunk.iter().map(|node| NodeId(node.id)));
            }
        }

        Ok(created_ids)
    }
}
