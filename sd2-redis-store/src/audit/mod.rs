//! Graph-scoped Redis metadata audit and conservative repair.
//!
//! Submodules:
//! - [`scan`]: read-only helpers that collect candidate stale members
//! - [`repair`]: lock-bound rechecks performed during the repair pass
//! - [`tests`]: unit tests for [`GraphMetadataAuditReport`] (no Redis required)

use cypher_core::error::StorageError;
use cypher_core::storage::validate_graph_name;
use redis::ConnectionLike;

use crate::keys::{
    key_label, key_label_names, key_propidx_manifest, key_reltype, key_reltype_names,
};
use crate::lock::WRITE_LOCK_TTL_MS;
use crate::writes::commit::{run_commit, Commit, Outcome};
use crate::RedisGraphStore;

mod finalize;
mod repair;
mod scan;

pub use finalize::FinalizeDeleteReport;

#[cfg(test)]
mod tests;

/// Result of a graph-scoped Redis metadata audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphMetadataAuditReport {
    pub graph: String,
    pub repair: bool,
    pub stale_labels: Vec<String>,
    pub stale_reltypes: Vec<String>,
    pub stale_propidx: Vec<String>,
    pub deleting_orphaned: bool,
}

impl RedisGraphStore {
    /// Run the read-only audit pass on a connection-like and return the
    /// candidate report alongside the live `deleting` flag (so a follow-up
    /// repair pass can re-check under a write lock).
    ///
    /// Returns `None` (with no work performed) if the graph is neither
    /// registered nor in the deleting state — caller should map that to
    /// `GraphNotFound`.
    pub(crate) fn audit_graph_metadata_read_pass_on(
        &self,
        conn: &mut dyn ConnectionLike,
        graph: &str,
        repair: bool,
    ) -> Result<Option<GraphMetadataAuditReport>, StorageError> {
        let (registered, deleting) = self.graph_registry_state_on(conn, graph)?;
        if !registered && !deleting {
            return Ok(None);
        }

        let label_members = self.read_set_members(conn, &self.kp(key_label_names(graph)))?;
        let reltype_members = self.read_set_members(conn, &self.kp(key_reltype_names(graph)))?;
        let propidx_members = self.read_set_members(conn, &self.kp(key_propidx_manifest(graph)))?;

        let mut stale_labels = self.collect_stale_labels_on(conn, graph, &label_members)?;
        let mut stale_reltypes = self.collect_stale_reltypes_on(conn, graph, &reltype_members)?;
        let mut stale_propidx = self.collect_stale_propidx_on(conn, graph, &propidx_members)?;
        stale_labels.sort();
        stale_reltypes.sort();
        stale_propidx.sort();
        let deleting_orphaned = deleting && self.graph_cleanup_roots_absent_on(conn, graph)?;

        Ok(Some(GraphMetadataAuditReport {
            graph: graph.to_string(),
            repair,
            stale_labels,
            stale_reltypes,
            stale_propidx,
            deleting_orphaned,
        }))
    }

    /// Audit Redis-only graph metadata and optionally prune provably stale state.
    ///
    /// This intentionally stays graph-scoped and conservative:
    /// - `_labels` members are stale only when their backing label set is empty
    /// - `_reltypes` members are stale only when their backing reltype set is empty
    /// - `_propidx` members are stale only when the referenced propidx key is gone
    /// - `_deleting` is reported when delete-time cleanup roots are already gone,
    ///   but audit never finalizes or clears deletion state automatically
    pub fn audit_graph_metadata(
        &self,
        graph: &str,
        repair: bool,
    ) -> Result<GraphMetadataAuditReport, StorageError> {
        validate_graph_name(graph)?;

        let mut conn = self.conn()?;
        let report = self
            .audit_graph_metadata_read_pass_on(conn.as_mut(), graph, repair)?
            .ok_or_else(|| StorageError::GraphNotFound {
                name: graph.to_string(),
            })?;

        drop(conn);

        if !repair
            || (report.stale_labels.is_empty()
                && report.stale_reltypes.is_empty()
                && report.stale_propidx.is_empty())
        {
            return Ok(report);
        }

        let candidate_labels = report.stale_labels;
        let candidate_reltypes = report.stale_reltypes;
        let candidate_propidx = report.stale_propidx;

        self.with_graph_write_lock(graph, WRITE_LOCK_TTL_MS * 2, 3, 50, |conn| {
            let (registered, deleting) = self.graph_registry_state_on(conn.as_mut(), graph)?;
            if !registered && !deleting {
                return Err(StorageError::GraphNotFound {
                    name: graph.to_string(),
                });
            }

            // Entity writes take no lock, so one may register a label, type
            // or index key again at any moment. Prune in one guarded commit
            // that holds only while every pruned entry is still unused, and
            // recheck when it does not.
            let (stale_labels, stale_reltypes, stale_propidx) = loop {
                let mut stale_labels =
                    self.recheck_stale_labels_under_lock(conn, graph, &candidate_labels)?;
                let mut stale_reltypes =
                    self.recheck_stale_reltypes_under_lock(conn, graph, &candidate_reltypes)?;
                let mut stale_propidx =
                    self.recheck_stale_propidx_under_lock(conn, graph, &candidate_propidx)?;
                stale_labels.sort();
                stale_reltypes.sort();
                stale_propidx.sort();

                let mut prune = Commit::new();
                for label in &stale_labels {
                    prune.set_is::<&str>(&self.kp(key_label(graph, label)), &[]);
                }
                for reltype in &stale_reltypes {
                    prune.set_is::<&str>(&self.kp(key_reltype(graph, reltype)), &[]);
                }
                for member in &stale_propidx {
                    if self.propidx_member_matches_graph(graph, member) {
                        prune.exists(member, false);
                    }
                }
                if !stale_labels.is_empty() {
                    prune.srem(
                        &self.kp(key_label_names(graph)),
                        stale_labels.iter().cloned(),
                    );
                }
                if !stale_reltypes.is_empty() {
                    prune.srem(
                        &self.kp(key_reltype_names(graph)),
                        stale_reltypes.iter().cloned(),
                    );
                }
                if !stale_propidx.is_empty() {
                    prune.srem(
                        &self.kp(key_propidx_manifest(graph)),
                        stale_propidx.iter().cloned(),
                    );
                }
                conn.renew_lock()?;
                if run_commit(conn.as_mut(), &prune)? == Outcome::Applied {
                    break (stale_labels, stale_reltypes, stale_propidx);
                }
            };

            let deleting_orphaned =
                deleting && self.graph_cleanup_roots_absent_on(conn.as_mut(), graph)?;

            Ok(GraphMetadataAuditReport {
                graph: graph.to_string(),
                repair,
                stale_labels,
                stale_reltypes,
                stale_propidx,
                deleting_orphaned,
            })
        })
    }
}
