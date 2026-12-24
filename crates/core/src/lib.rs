//! Sidewinder's core: the graph format, what a route costs, finding it, snapping
//! points to the network, and turning a route into steps a rider can follow.
//! Everything a server needs; building graphs is `sidewinder-build`'s.

pub mod alternatives;
pub mod audit;
pub mod car;
pub mod compare;
pub mod corridors;
pub mod cost;
pub mod coverage;
pub mod credit;
pub mod crossings;
pub mod cues;
pub mod elevation_holes;
pub mod env;
pub mod geo;
pub mod graph;
pub mod hierarchy;
pub mod instructions;
pub mod isochrone;
pub mod kinds;
pub mod lanes;
pub mod loops;
pub mod matching;
pub mod median_links;
pub mod memory;
pub mod outline;
pub mod parks;
pub mod pass;
pub mod plan;
pub mod preferences;
pub mod rider_ends;
pub mod route;
pub mod search;
pub mod sections;
pub mod sha256;
pub mod sketch;
pub mod snap;
pub mod summary;
pub mod tradeoffs;
pub mod via_bans;
pub mod weight_cache;

#[cfg(any(test, feature = "test-support"))]
extern crate self as sidewinder_core;
/// Small explicit networks and a slow reference search, for tests: this
/// crate's, and with the `test-support` feature, those of crates built on it.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
