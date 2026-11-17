//! Feature gates (design notes section 3): what a portal key's tier
//! lets it use. The engine names what it does as capabilities (stable ids,
//! the 403's `feature`); the tier catalogue decides which a plan includes
//! (`Keys::refuse`; accounts' `tiers::Feature` is the table of ids to bits).
//! `require_key` puts the request's `Grant` in its extensions and checks the endpoint gates
//! (each `Endpoint`'s) before any metering; each handler checks its request
//! gates here, once its body is read and before any search.
//!
//! Only a tier's plan carries a feature set. Store and environment keys,
//! a client's among them, carry none and are never gated.

use crate::admission::Refusal;
use crate::clients::{Access, Identity};
use crate::{App, Problem, ProblemCode};
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sidewinder_core::cost::Params;
use sidewinder_core::graph::haversine;

/// Something a request can use that a plan may leave out, by its stable id
/// (design notes 1.4). The ids are public: a refusal names one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Capability(pub &'static str);

impl Capability {
    // The engine's endpoint gates.
    pub const TRANSIT: Capability = Capability("transit");
    pub const ISOCHRONE: Capability = Capability("isochrone");
    pub const MATRIX: Capability = Capability("matrix");
    pub const LOOP: Capability = Capability("loop");
    pub const SKETCH: Capability = Capability("sketch");
    pub const ANNOTATE: Capability = Capability("annotate");
    pub const DETOURS: Capability = Capability("detours");
    // The engine's request gates.
    pub const BIKE_SHARE: Capability = Capability("bike_share");
    pub const PASS_BY: Capability = Capability("pass_by");
    pub const PASS_PLACES: Capability = Capability("pass_places");
    pub const PREFERENCES: Capability = Capability("preferences");
    pub const MODIFIERS: Capability = Capability("modifiers");
    pub const LONG_TRIPS: Capability = Capability("long_trips");
    pub const DRIVING: Capability = Capability("driving");
}

/// What a request's key may use, fixed once its identity is resolved: the
/// request extension the key check inserts.
#[derive(Clone)]
pub struct Grant {
    /// Who the key is; None on a server with no keys.
    pub(crate) identity: Option<Identity>,
    pub(crate) access: Access,
    /// Whether the key's plan drives. From the identity, never from access:
    /// a keyless server is Internal but doesn't drive.
    pub(crate) drives: bool,
}

impl Grant {
    pub(crate) fn of(identity: Option<&Identity>) -> Self {
        Self {
            identity: identity.cloned(),
            access: Access::new(identity),
            drives: identity.is_some_and(|i| i.drives),
        }
    }
}

/// The refusal: 403 `not_in_plan`, naming the capability as the plans
/// name it for a person and by its id for code.
pub(crate) fn refusal(refusal: Refusal) -> Response {
    let mut response = (
        StatusCode::FORBIDDEN,
        Json(json!({"code": "not_in_plan", "message": format!("Your plan doesn't include {}.", refusal.name), "feature": refusal.capability.0})),
    )
        .into_response();
    response.extensions_mut().insert(ProblemCode("not_in_plan"));
    response
}

/// The request gates: refused when `uses` names a capability the key's plan
/// leaves out, the first in the plans' order.
#[allow(clippy::result_large_err)]
pub(crate) fn check(app: &App, grant: &Grant, uses: &[Capability]) -> Result<(), Response> {
    match grant.identity.as_ref().and_then(|who| app.keys.refuse(who, uses)) {
        Some(r) => Err(refusal(r)),
        None => Ok(()),
    }
}

/// A car request (route, snap): `driving`, to check with its other uses, or
/// the 400. A key whose plan drives (internal, a store plan with `driving`,
/// or a tier listing it) needs nothing. Otherwise, while no plan offers
/// `driving`, a car request is "There's no car mode.", as before tiers; once
/// one does, a key whose plan leaves it out is refused `not_in_plan`. Store
/// and environment keys whose plan doesn't drive keep the 400.
#[allow(clippy::result_large_err)]
pub(crate) fn driving(app: &App, grant: &Grant) -> Result<Option<Capability>, Response> {
    if grant.drives {
        return Ok(None);
    }
    let refused = || grant.identity.as_ref().and_then(|who| app.keys.refuse(who, &[Capability::DRIVING])).is_some();
    if app.keys.offers(Capability::DRIVING) && refused() {
        return Ok(Some(Capability::DRIVING));
    }
    Err(crate::answer(Err(Problem::bad("There's no car mode."))))
}

/// `preferences` and `modifiers` as a request sends them, before it's read:
/// at its top, in a journey's `walk` and `bike`, and in places along's
/// `detours`. Sent means present and not null, whatever it holds.
pub fn street_uses(body: &Value) -> Vec<Capability> {
    let sent = |o: &Value, key: &str| o.get(key).is_some_and(|v| !v.is_null());
    let mut uses = Vec::new();
    for o in [Some(body), body.get("walk"), body.get("bike"), body.get("detours")].into_iter().flatten() {
        for (key, capability) in [("preferences", Capability::PREFERENCES), ("modifiers", Capability::MODIFIERS)] {
            if sent(o, key) && !uses.contains(&capability) {
                uses.push(capability);
            }
        }
    }
    uses
}

/// Whether any leg between consecutive stops is the engine's long leg:
/// `long_leg_m` or more in a straight line, the test the search uses for its
/// estimate. Points that aren't on the map are left to the route's own checks.
pub(crate) fn long_leg(stops: &[[f64; 2]], params: &Params) -> bool {
    stops.windows(2).any(|w| haversine(w[0], w[1]) >= f64::from(params.long_leg_m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn street_uses_are_what_is_sent() {
        let p = Capability::PREFERENCES;
        let m = Capability::MODIFIERS;
        assert_eq!(street_uses(&json!({})), []);
        assert_eq!(street_uses(&json!({"preferences": null, "modifiers": null})), []);
        assert_eq!(street_uses(&json!({"preferences": {}})), [p]);
        assert_eq!(street_uses(&json!({"modifiers": {"cargo": false}})), [m]);
        assert_eq!(street_uses(&json!({"walk": {"preferences": {}}})), [p]);
        assert_eq!(street_uses(&json!({"bike": {"profile": "safer"}})), []);
        assert_eq!(street_uses(&json!({"detours": {"modifiers": {}, "preferences": {}}})), [p, m]);
        assert_eq!(street_uses(&json!({"preferences": {}, "walk": {"preferences": {}}})), [p]);
        assert_eq!(street_uses(&json!([1, 2])), []);
    }
}
