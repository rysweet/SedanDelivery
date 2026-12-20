// writes/ -- All GraphStore write method implementations for RedisGraphStore.
//
// Split into focused sub-modules:
//   - commit:  Guarded commits: each entity write as one all-or-nothing step
//   - helpers: Pure utility functions (ID extraction, property cleaning)
//   - nodes:   Node create/update/delete/batch operations
//   - edges:   Edge create/update/delete operations (split into create/properties/delete/batch)
//   - graphs:  Graph lifecycle (create_graph, delete_graph)

pub(crate) mod commit;
pub(crate) mod helpers;

mod edges;
mod graphs;
mod nodes;
