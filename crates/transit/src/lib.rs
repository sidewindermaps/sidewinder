//! Sidewinder's public transit (docs/TRANSIT.md, #98): GTFS feeds read into a
//! timetable file beside a region's map, linked to the map's streets, and
//! searched with RAPTOR from the stops the rider's own way reaches.

pub mod bikes;
pub mod build;
pub mod gtfs;
pub mod last;
pub mod ledger;
pub mod link;
pub mod names;
pub mod plan;
pub mod raptor;
pub mod tt;

pub use tt::Timetable;
