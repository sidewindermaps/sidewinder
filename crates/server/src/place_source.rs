//! What a route reads of places (design notes, section 3):
//! the places along its line, for `passPlaces`, and a place's outline, for
//! a pass-by point's `place`. Routing stays the engine's; where the places
//! come from is a source's. The places index is one (`places::Places`).

use serde_json::Value;
use sidewinder_core::outline::Polygons;

/// Where a route's places come from.
pub trait PlaceSource: Send + Sync + 'static {
    /// The places along `line` that `ask` asks for, from the one snapshot
    /// that covers the line's start, read in one call. Err("unavailable")
    /// when nothing is loaded at all (no stamp); Ok(None) when nothing
    /// covers the start.
    fn along(&self, line: &[[f64; 2]], ask: &AlongAsk) -> Result<Option<Along>, &'static str>;
    /// A place's point and outline by id, near `near`: None for an unknown
    /// or closed place, one without an outline, or a source it couldn't read.
    fn outline(&self, near: [f64; 2], id: &str) -> Option<([f64; 2], Polygons)>;
}

/// What a route asks of the places along its line.
pub struct AlongAsk<'a> {
    /// Metres either side of the line.
    pub corridor: f64,
    /// At most this many places.
    pub limit: usize,
    pub interests: &'a [String],
    /// Place ids left out.
    pub exclude: &'a [String],
    /// When set, return only places whose id is in this list (still subject
    /// to the corridor, interests, exclude, chains and `qualifies`). A source
    /// should return every matching id in the corridor whatever its usual
    /// cap (`limit`).
    pub only: Option<&'a [String]>,
    /// Whether chains may be passed.
    pub chains: bool,
    /// Every place in the corridor, whatever its interests or score (a
    /// turn's corner landmark), rather than those `interests` ask for (with
    /// no interests: the sights and the places with any interest).
    pub every: bool,
    /// The planner's floors on a place's detour score and quality, applied
    /// before outlines are read.
    pub qualifies: &'a dyn Fn(Option<f64>, Option<f64>) -> bool,
}

/// The places along a line, from one snapshot.
pub struct Along {
    /// `meta.places`' entry ({region, builtAt}) of the snapshot chosen,
    /// present even when reading it failed.
    pub stamp: Value,
    /// The places, or "busy" (past the source's deadline) or "unavailable"
    /// (the snapshot couldn't be read): `passPlaces.error`.
    pub found: Result<Found, &'static str>,
}

/// The places found, in the source's order.
pub struct Found {
    pub places: Vec<Passable>,
    /// Interests the source doesn't know.
    pub unknown: Vec<String>,
    /// The credits for a union of places' `sources`, in the source's order.
    pub credits: Box<dyn Fn(u64) -> Vec<Value> + Send + Sync>,
}

/// A place a route may pass.
pub struct Passable {
    /// As `/v1/places/along` answers it.
    pub row: Value,
    pub id: String,
    pub name: String,
    pub point: [f64; 2],
    pub score: Option<f64>,
    pub quality: Option<f64>,
    pub outline: Option<Polygons>,
    /// The source's own bits, for `Found::credits`.
    pub sources: u64,
}
