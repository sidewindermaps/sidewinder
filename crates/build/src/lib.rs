//! Building Sidewinder graphs: reading an OpenStreetMap extract, what its tags
//! mean, elevation from Copernicus, and the graph file `sidewinder-core` serves.

mod bridges;
pub mod build;
pub mod car;
pub mod conditional;
pub mod countries;
pub mod dem;
pub mod map_areas;
mod mapped_arrays;
pub mod osm;
pub mod region_area;
mod restrictions;
mod section_writer;
pub mod sides;
pub mod tags;
mod via_ways;

pub use build::{BuildStats, build};
pub use restrictions::RestrictionStats;
pub use via_ways::supported as via_kind_supported;
mod car_network;
mod rider_network;

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../core/tests/support/mod.rs"]
mod test_support;
