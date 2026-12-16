//! Reading OpenStreetMap extracts, for everything in Sidewinder that reads
//! them.
//!
//! - [`pbf`]: an extract's blocks on every core, read in place: blobs with
//!   pread into a thread's buffer, inflated into another, the protobuf
//!   walked by hand without copies. On a sorted extract (nodes, then ways,
//!   then relations, each by id) the blocks holding each kind are found by
//!   a binary search, so a pass over ways unpacks only the ways' blocks.
//! - [`nodes`]: where the nodes a reader wants are, by id, filled from the
//!   node blocks on every core.
//! - [`area`]: closed ways and multipolygon relations' member ways
//!   assembled into polygons, as osmium's export assembles them.
//!
//! The graph build and its areas, visual tiles, and geocoding read through it.

pub mod area;
pub mod nodes;
pub mod pbf;

/// Tiny uncompressed OSM PBF builder for integration tests.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;

pub use nodes::Nodes;
pub use pbf::{Block, Pbf, Ty};
