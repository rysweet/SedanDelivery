// indexing.rs — Property index management for RedisGraphStore.

use indexmap::IndexMap;

use redis::ConnectionLike;

use cypher_core::error::StorageError;
use cypher_core::serde_value::json_to_props;
use cypher_core::storage::IndexDescriptor;
use cypher_core::types::Value;

use crate::connection::RedisConn;
use crate::keys::{
    key_graph_deleting, key_graph_lock_fence, key_indexes, key_indexes_building, key_label,
    key_node, key_propidx, key_propidx_manifest, value_to_index_key, IDX_SEP,
};
use crate::lock::WRITE_LOCK_TTL_MS;
use crate::locked_conn::LockedRedisConn;
use crate::reads::{for_each_set_page_locked, smembers_threshold};
use crate::validation::{validate_label, validate_property_key};
use crate::writes::commit::{
    commit_with_retry, guarded_incrby, retry_on_conflict, run_commit, Commit, Plan,
};
use crate::RedisGraphStore;

/// Configurable index-building batch size, read from `GQL_REDIS_INDEX_BATCH_SIZE`
/// env var (default 500, minimum 1).
fn index_batch_size() -> usize {
    static SIZE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        cypher_core::config::parse_env_min("GQL_REDIS_INDEX_BATCH_SIZE", 500usize, 1)
    })
}

impl RedisGraphStore {
    const INDEX_BUILD_LOCK_TTL_MS: u64 = WRITE_LOCK_TTL_MS * 12;

    /// Check which indexes exist for a given graph (returns set of "label\x00property" strings).
    pub(crate) fn active_indexes(
        &self,
        conn: &mut dyn ConnectionLike,
        graph: &str,
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        let members: Vec<String> = redis::cmd("SMEMBERS")
            .arg(self.kp(key_indexes(graph)))
            .query(conn)
            .map_err(crate::backend_storage_error)?;
        Ok(members.into_iter().collect())
    }

    /// Reads the graph's fence counter, then checks that the graph exists
    /// (`GraphNotFound` otherwise), and returns the counter's value.
    ///
    /// The counter moves whenever a graph-level operation takes the graph
    /// lock, and again in the same step in which `delete_graph` or
    /// `finalize_delete` clears the `_deleting` marker. A write that guards
    /// the value read here can therefore not land in a graph that was
    /// deleted (or deleted and created again) after this check.
    pub(crate) fn graph_fence(
        &self,
        conn: &mut dyn ConnectionLike,
        graph: &str,
    ) -> Result<Option<String>, StorageError> {
        let fence: Option<String> = redis::cmd("GET")
            .arg(self.kp(key_graph_lock_fence(graph)))
            .query(&mut *conn)
            .map_err(crate::backend_storage_error)?;
        self.require_graph_on(conn, graph)?;
        Ok(fence)
    }

    /// Reserves `count` consecutive IDs from counter `seq_key` and returns the
    /// last one. The counter only moves while the graph still exists and is
    /// not being deleted, so a writer that races `delete_graph` cannot bring
    /// back the counter of a deleted graph.
    pub(crate) fn allocate_ids(
        &self,
        conn: &mut RedisConn,
        graph: &str,
        seq_key: &str,
        count: i64,
    ) -> Result<i64, StorageError> {
        let fence_key = self.kp(key_graph_lock_fence(graph));
        let deleting_key = self.kp(key_graph_deleting(graph));
        let end = retry_on_conflict(|| {
            let fence = self.graph_fence(conn.as_mut(), graph)?;
            guarded_incrby(
                conn.as_mut(),
                seq_key,
                &deleting_key,
                &fence_key,
                fence.as_deref(),
                count,
            )
        })?;
        if end <= 0 || end < count {
            return Err(StorageError::IdOverflow {
                graph: graph.to_string(),
            });
        }
        Ok(end)
    }

    /// Adds to `commit` the guards every entity write carries and returns the
    /// property indexes the write must keep up to date.
    ///
    /// The guards: the graph still exists, no graph-level operation has
    /// started since it was checked (the fence counter is unchanged; see
    /// [`Self::graph_fence`]), the graph is not being deleted and, with
    /// `indexes`, the sets of indexes in use and being built are still the
    /// ones read here. A write that read the index sets just before
    /// `create_index` or `drop_index` changed them is therefore retried with
    /// the new sets, and a write whose graph is gone fails with
    /// `GraphNotFound` instead of retrying.
    pub(crate) fn guard_entity_write(
        &self,
        conn: &mut dyn ConnectionLike,
        graph: &str,
        commit: &mut Commit,
        indexes: bool,
    ) -> Result<Vec<String>, StorageError> {
        let fence = self.graph_fence(&mut *conn, graph)?;
        commit.value_is(&self.kp(key_graph_lock_fence(graph)), fence.as_deref());
        commit.exists(&self.kp(key_graph_deleting(graph)), false);
        if !indexes {
            return Ok(Vec::new());
        }
        let mut specs = Vec::new();
        for key in [
            self.kp(key_indexes(graph)),
            self.kp(key_indexes_building(graph)),
        ] {
            let mut members: Vec<String> = redis::cmd("SMEMBERS")
                .arg(&key)
                .query(&mut *conn)
                .map_err(crate::backend_storage_error)?;
            members.sort();
            commit.set_is(&key, &members);
            specs.extend(members);
        }
        specs.sort();
        specs.dedup();
        Ok(specs)
    }

    /// Adds to `commit` the property-index entries of a node (`add`), or
    /// their removal, for the indexes in `indexes` that cover one of
    /// `labels`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn index_changes(
        &self,
        commit: &mut Commit,
        graph: &str,
        indexes: &[String],
        node_id: u64,
        labels: &[String],
        properties: &IndexMap<String, Value>,
        add: bool,
    ) {
        let manifest_key = self.kp(key_propidx_manifest(graph));
        for spec in indexes {
            let Some((idx_label, idx_prop)) = spec.split_once(IDX_SEP) else {
                continue;
            };
            if !labels.iter().any(|label| label == idx_label) {
                continue;
            }
            let Some(val) = properties.get(idx_prop) else {
                continue;
            };
            if val.is_null() {
                continue;
            }
            let vkey = value_to_index_key(val);
            let propidx_key = self.kp(key_propidx(graph, idx_label, idx_prop, &vkey));
            if add {
                commit.sadd(&manifest_key, [propidx_key.clone()]);
                commit.sadd(&propidx_key, [node_id.to_string()]);
            } else {
                commit.srem(&propidx_key, [node_id.to_string()]);
            }
        }
    }

    // ── GraphStore trait method implementations for indexing ──────────────────

    pub(crate) fn list_indexes_impl(
        &self,
        graph: &str,
    ) -> Result<Vec<IndexDescriptor>, StorageError> {
        let mut conn = self.conn()?;
        self.require_graph_on(conn.as_mut(), graph)?;
        self.list_indexes_on(conn.as_mut(), graph)
    }

    /// Read the registered index set for a graph and decode each member into
    /// an `IndexDescriptor`. Members that do not contain `IDX_SEP` are skipped.
    pub(crate) fn list_indexes_on(
        &self,
        conn: &mut dyn ConnectionLike,
        graph: &str,
    ) -> Result<Vec<IndexDescriptor>, StorageError> {
        let members: Vec<String> = redis::cmd("SMEMBERS")
            .arg(self.kp(key_indexes(graph)))
            .query(conn)
            .map_err(crate::backend_storage_error)?;
        let mut result = Vec::new();
        for m in members {
            if let Some((label, property)) = m.split_once(IDX_SEP) {
                result.push(IndexDescriptor {
                    label: label.to_string(),
                    property: property.to_string(),
                });
            }
        }
        Ok(result)
    }

    pub(crate) fn create_index_impl(
        &self,
        graph: &str,
        label: &str,
        property: &str,
    ) -> Result<(), StorageError> {
        validate_label(label)?;
        validate_property_key(property)?;
        self.with_graph_write_lock(graph, Self::INDEX_BUILD_LOCK_TTL_MS, 10, 100, |conn| {
            self.require_graph_on(conn.as_mut(), graph)?;
            let spec = format!("{label}{IDX_SEP}{property}");
            let indexes_key = self.kp(key_indexes(graph));
            let building_key = self.kp(key_indexes_building(graph));
            // An index not in use may still have entries that a drop or a
            // build that stopped part-way left behind. Take it out of the
            // build set, so that no writer keeps it, and clear them; the fill
            // below then starts from nothing. An index in use is filled again
            // as it is, so that queries keep their results meanwhile.
            let in_use: bool = redis::cmd("SISMEMBER")
                .arg(&indexes_key)
                .arg(&spec)
                .query(conn.as_mut())
                .map_err(crate::backend_storage_error)?;
            if !in_use {
                let mut stop = Commit::new();
                stop.srem(&building_key, [spec.clone()]);
                run_commit(conn.as_mut(), &stop)?;
                self.clear_index_entries(conn, graph, label, property)?;
            }
            // From here on every entity write keeps the new index up to date
            // (entity writes take no lock), while queries do not use it yet.
            let mut register = Commit::new();
            register.sadd(&building_key, [spec.clone()]);
            run_commit(conn.as_mut(), &register)?;

            // Fill the index from the nodes that carry the label. Each chunk
            // is one guarded commit over the nodes it indexes, so an entry
            // never lands for a value a concurrent write has already changed.
            let batch_size = index_batch_size();
            let label_key = self.kp(key_label(graph, label));
            let manifest_key = self.kp(key_propidx_manifest(graph));
            for_each_set_page_locked(conn, &label_key, smembers_threshold(), |conn, node_ids| {
                let ids: Vec<u64> = node_ids
                    .iter()
                    .filter_map(|id| id.parse::<u64>().ok())
                    .collect();
                for chunk in ids.chunks(batch_size) {
                    conn.renew_lock()?;
                    commit_with_retry(conn, |conn| {
                        let mut read_pipe = conn.pipeline();
                        for id in chunk {
                            read_pipe
                                .cmd("HMGET")
                                .arg(self.kp(key_node(graph, *id)))
                                .arg("labels")
                                .arg("props");
                        }
                        let raw: Vec<Vec<Option<String>>> = read_pipe
                            .query(conn)
                            .map_err(crate::backend_storage_error)?;
                        let mut fill = Commit::new();
                        for (id, fields) in chunk.iter().zip(raw.iter()) {
                            let (Some(Some(labels_json)), Some(Some(props_json))) =
                                (fields.first(), fields.get(1))
                            else {
                                continue;
                            };
                            let labels: Vec<String> =
                                serde_json::from_str(labels_json).unwrap_or_default();
                            if !labels.iter().any(|l| l == label) {
                                continue;
                            }
                            let Ok(properties) = json_to_props(props_json) else {
                                continue;
                            };
                            let Some(val) = properties.get(property) else {
                                continue;
                            };
                            if val.is_null() {
                                continue;
                            }
                            let node_key = self.kp(key_node(graph, *id));
                            fill.field_is(&node_key, "labels", Some(labels_json));
                            fill.field_is(&node_key, "props", Some(props_json));
                            let vkey = value_to_index_key(val);
                            let propidx_key = self.kp(key_propidx(graph, label, property, &vkey));
                            fill.sadd(&manifest_key, [propidx_key.clone()]);
                            fill.sadd(&propidx_key, [id.to_string()]);
                        }
                        Ok(Plan::Commit(fill, ()))
                    })?;
                }
                Ok(())
            })?;

            // Queries may use the index now that it is complete.
            conn.renew_lock()?;
            let mut activate = Commit::new();
            activate.srem(&building_key, [spec.clone()]);
            activate.sadd(&indexes_key, [spec]);
            run_commit(conn.as_mut(), &activate)?;
            Ok(())
        })
    }

    /// Deletes every entry of one property index, found through the graph's
    /// manifest of index keys, and takes those keys out of the manifest.
    ///
    /// Call it only while the index is in neither `indexes` nor
    /// `indexes_building`. No writer then adds to the index's keys, and every
    /// key was put in the manifest in the same commit as its first member, so
    /// the manifest lists them all, including the keys of values that nodes
    /// no longer hold.
    fn clear_index_entries(
        &self,
        conn: &mut LockedRedisConn,
        graph: &str,
        label: &str,
        property: &str,
    ) -> Result<(), StorageError> {
        let manifest_key = self.kp(key_propidx_manifest(graph));
        let index_prefix = self.kp(key_propidx(graph, label, property, ""));
        let mut keys: Vec<String> = Vec::new();
        for_each_set_page_locked(conn, &manifest_key, smembers_threshold(), |_, members| {
            keys.extend(
                members
                    .into_iter()
                    .filter(|key| key.starts_with(&index_prefix)),
            );
            Ok(())
        })?;
        keys.sort_unstable();
        keys.dedup();
        for chunk in keys.chunks(100) {
            conn.renew_lock()?;
            let mut clear = Commit::new();
            for key in chunk {
                clear.del(key);
            }
            clear.srem(&manifest_key, chunk);
            run_commit(conn.as_mut(), &clear)?;
        }
        Ok(())
    }

    pub(crate) fn drop_index_impl(
        &self,
        graph: &str,
        label: &str,
        property: &str,
    ) -> Result<(), StorageError> {
        validate_label(label)?;
        validate_property_key(property)?;
        self.with_graph_write_lock(graph, WRITE_LOCK_TTL_MS, 3, 50, |conn| {
            self.require_graph_on(conn.as_mut(), graph)?;
            conn.renew_lock()?;
            // Remove the metadata entry from the indexes in use and in build.
            // Entity writes that read the old sets are retried by their
            // guards, so none adds an entry after this point.
            let spec = format!("{label}{IDX_SEP}{property}");
            let mut unregister = Commit::new();
            unregister.srem(&self.kp(key_indexes(graph)), [spec.clone()]);
            unregister.srem(&self.kp(key_indexes_building(graph)), [spec]);
            run_commit(conn.as_mut(), &unregister)?;

            // Writers no longer add to the index's keys, so the manifest
            // lists every one of them, whatever the nodes hold by now.
            self.clear_index_entries(conn, graph, label, property)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod active_indexes_tests {
    //! Mock-driven tests for [`RedisGraphStore::active_indexes`]. The other
    //! indexing helpers in this file require a `LockedRedisConn` and are
    //! exercised by the live-Redis integration suite.

    use super::*;
    use redis::{Arg, Cmd, RedisError, RedisResult, Value as RedisValue};
    use std::collections::VecDeque;

    struct ScriptedSmembersConn(VecDeque<RedisResult<RedisValue>>);
    impl ScriptedSmembersConn {
        fn ok(v: &[&str]) -> Self {
            let mut q = VecDeque::new();
            q.push_back(Ok(RedisValue::Array(
                v.iter()
                    .map(|s| RedisValue::BulkString(s.as_bytes().to_vec()))
                    .collect(),
            )));
            Self(q)
        }
        fn err() -> Self {
            let mut q = VecDeque::new();
            q.push_back(Err(RedisError::from((redis::ErrorKind::Io, "smembers"))));
            Self(q)
        }
    }
    impl ConnectionLike for ScriptedSmembersConn {
        fn req_packed_command(&mut self, _cmd: &[u8]) -> RedisResult<RedisValue> {
            panic!("not expected");
        }
        fn req_packed_commands(
            &mut self,
            _cmd: &[u8],
            _o: usize,
            _n: usize,
        ) -> RedisResult<Vec<RedisValue>> {
            panic!("not expected");
        }
        fn req_command(&mut self, cmd: &Cmd) -> RedisResult<RedisValue> {
            let name = cmd
                .args_iter()
                .next()
                .map(|a| match a {
                    Arg::Simple(b) => String::from_utf8_lossy(b).to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            assert_eq!(name, "SMEMBERS");
            self.0.pop_front().expect("queue empty")
        }
        fn get_db(&self) -> i64 {
            0
        }
        fn check_connection(&mut self) -> bool {
            true
        }
        fn is_open(&self) -> bool {
            true
        }
    }

    fn store() -> RedisGraphStore {
        RedisGraphStore::new_for_testing()
    }

    #[test]
    fn active_indexes_returns_set_of_members() {
        let s = store();
        let mut conn = ScriptedSmembersConn::ok(&["Person\x00name", "Movie\x00title"]);
        let set = s.active_indexes(&mut conn, "g").unwrap();
        assert_eq!(set.len(), 2);
        assert!(set.contains("Person\x00name"));
        assert!(set.contains("Movie\x00title"));
    }

    #[test]
    fn active_indexes_returns_empty_set_when_no_indexes_registered() {
        let s = store();
        let mut conn = ScriptedSmembersConn::ok(&[]);
        let set = s.active_indexes(&mut conn, "g").unwrap();
        assert!(set.is_empty());
    }

    #[test]
    fn active_indexes_propagates_backend_error() {
        let s = store();
        let mut conn = ScriptedSmembersConn::err();
        let err = s.active_indexes(&mut conn, "g").unwrap_err();
        assert!(matches!(err, StorageError::Backend { .. }));
    }

    #[test]
    fn index_batch_size_is_positive() {
        // Reading the configured batch size must succeed and produce at least 1.
        assert!(super::index_batch_size() >= 1);
        // Cached on second call.
        assert_eq!(super::index_batch_size(), super::index_batch_size());
    }

    #[test]
    fn list_indexes_on_decodes_members_into_descriptors() {
        let s = store();
        let mut conn = ScriptedSmembersConn::ok(&["Person\x00name", "Movie\x00title"]);
        let mut descs = s.list_indexes_on(&mut conn, "g").unwrap();
        descs.sort_by(|a, b| a.label.cmp(&b.label));
        assert_eq!(descs.len(), 2);
        assert_eq!(descs[0].label, "Movie");
        assert_eq!(descs[0].property, "title");
        assert_eq!(descs[1].label, "Person");
        assert_eq!(descs[1].property, "name");
    }

    #[test]
    fn list_indexes_on_skips_members_missing_separator() {
        let s = store();
        let mut conn = ScriptedSmembersConn::ok(&["malformed-no-sep", "Good\x00prop"]);
        let descs = s.list_indexes_on(&mut conn, "g").unwrap();
        assert_eq!(descs.len(), 1);
        assert_eq!(descs[0].label, "Good");
        assert_eq!(descs[0].property, "prop");
    }

    #[test]
    fn list_indexes_on_returns_empty_for_unindexed_graph() {
        let s = store();
        let mut conn = ScriptedSmembersConn::ok(&[]);
        let descs = s.list_indexes_on(&mut conn, "g").unwrap();
        assert!(descs.is_empty());
    }

    #[test]
    fn list_indexes_on_propagates_smembers_error() {
        let s = store();
        let mut conn = ScriptedSmembersConn::err();
        let err = s.list_indexes_on(&mut conn, "g").unwrap_err();
        assert!(matches!(err, StorageError::Backend { .. }));
    }
}
