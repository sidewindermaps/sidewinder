//! How much each stretch and turn costs a rider or a walker.
//!
//! A model (`Params`) gives the weights and prices; applying it to a graph gives
//! a `Metric`, which can be computed lazily (`Metric::lazy`) or cached across
//! all directions up front (`Metric::cached`).

mod explain;
mod lowering;
mod metric;
mod nearby;
mod params;
#[cfg(feature = "lazy-profile")]
mod profile;
mod rules;
#[cfg(test)]
mod tests;

pub use explain::{CostFactors, ExplainedStretch, RouteExplanation, explain_legs, explain_route};

pub(crate) use lowering::dominance_diff_count;
pub use lowering::{ExactDominance, bound, exact_dominance, is_penalty_only_over, lowering, modifier_factor_max, profile_lowering};
pub(crate) use metric::MetricReader;
pub use metric::{CACHE_MAX_EDGES, CertifyingTurnTable, Metric, Overlay};
pub use nearby::{SIGNAL_RADIUS_M, SIGNAL_RULES, nearby_signals, signals_within};
pub use params::{
    ALLEY, CLASS_DIALS, DEFAULT_CHAR_MAX_BOOST, INF, MAX_CHAR_BOOST, PARAM_ALIASES, Params, SIDEWALK_FACTOR, WEIGHTS_VERSION, canonical_model, min_secs_per_m,
    profile_only, tod_weights_for_local_time, tod_weights_for_local_time_quantized,
};
pub use rules::{
    Liberty, across_traffic, alleycat_opens_way, angle_delta, bearing_delta, bike_usable, class_dial_index, foot_usable, liberties, liberties_of,
    opened_bike_usable, opened_foot_usable, rider_stretch_possible, sight_priority, vibrant_flag,
};

#[cfg(feature = "lazy-profile")]
use crate::kinds;
#[cfg(feature = "lazy-profile")]
use rules::{
    BikeSpeedArgs, bike_priority, bike_priority_at_least, bike_speed, calm_streets, direct_streets, explore_streets, foot_priority, foot_speed,
    walk_calm_streets,
};
