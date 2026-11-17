//! Custom profiles (#84, #87; design notes): a mode, a start
//! (blank, or a built-in profile as a template), the preferences on it,
//! and the modifiers on top.
//!
//! A preference is a multiplier on what the start already charges for one
//! family of streets or prices, from 0.2 to 5 in 32 logarithmic steps, 1
//! being the start exactly (long-trips.md, call 3). Every preference reads the same
//! way: up means more of that family in the route (its stretches cheaper,
//! its prices lower), down means less. Nothing is ever banned.
//!
//! A landmark or hierarchy bound worked out under a model S bounds a model
//! T's costs when divided by λ, the most T can make any cost cheaper than S
//! does (`cost::lowering`): preferences that only raise costs keep the
//! start's estimate at full strength.

use crate::cost::{self, ALLEY, CLASS_DIALS, Params};
use crate::kinds::RoadClass;
use serde_json::{Map, Value, json};

/// The lowest and highest a preference can be.
pub const LOW: f64 = 0.2;
pub const HIGH: f64 = 5.0;
/// Steps either side of 1: 0.2 to 5 is 32 steps of 5^(1/16), about 1.106.
pub const STEPS: i32 = 16;

/// Old names a request may still use, each with its preference's name now
/// (#150): `lively` was `vibrant` until 1.2.0. A request may send either, or
/// both with the same value; answers carry the old name beside the new
/// (`echo`, health's lists) until clients have switched.
pub const OLD_NAMES: [(&str, &str); 1] = [("lively", "vibrant")];

/// A preference's name now, for its name or an old one.
pub fn current_name(name: &str) -> &str {
    OLD_NAMES.iter().find(|(old, _)| *old == name).map_or(name, |(_, now)| now)
}

/// Whether a key names a preference of either mode, by any of its names.
pub fn is_name(name: &str) -> bool {
    let name = current_name(name);
    BIKE.contains(&name) || WALK.contains(&name)
}

/// By bike, in the order health and the echo give them.
pub const BIKE: [&str; 18] = [
    "primary",
    "secondary",
    "tertiary",
    "residential",
    "service",
    "alleys",
    "cycleways",
    "paths",
    "steps",
    "fastRoads",
    "parks",
    "vibrant",
    "sights",
    "busy",
    "crossings",
    "turns",
    "detour",
    "hills",
];

/// On foot.
pub const WALK: [&str; 16] = [
    "primary",
    "secondary",
    "tertiary",
    "residential",
    "service",
    "alleys",
    "paths",
    "steps",
    "parks",
    "vibrant",
    "sights",
    "busy",
    "crossings",
    "detour",
    "sidewalks",
    "hills",
];

/// The road classes each road-type preference scales, by mode.
fn classes(name: &str, walk: bool) -> &'static [RoadClass] {
    use RoadClass::*;
    match (name, walk) {
        ("primary", _) => &[Primary, Trunk],
        ("secondary", _) => &[Secondary],
        ("tertiary", _) => &[Tertiary],
        ("residential", _) => &[Residential, Unclassified, LivingStreet, Road],
        ("service", _) => &[Service],
        ("cycleways", false) => &[Cycleway],
        ("paths", false) => &[Footway, Path, Pedestrian, Track, Bridleway],
        // A cycleway is a path to a walker.
        ("paths", true) => &[Footway, Path, Pedestrian, Cycleway, Track, Bridleway, Corridor],
        ("steps", _) => &[Steps],
        _ => &[],
    }
}

/// A preference's value at step `k` (-16 to 16): 5^(k/16).
pub fn step_value(k: i32) -> f64 {
    HIGH.powf(f64::from(k) / f64::from(STEPS))
}

/// The step nearest a value, or None outside 0.2 to 5 (a hair of rounding
/// either side is let through: 0.2 and 5 as a client writes them).
pub fn step_of(v: f64) -> Option<i32> {
    if !v.is_finite() || v < LOW * (1.0 - 1e-6) || v > HIGH * (1.0 + 1e-6) {
        return None;
    }
    Some(((v.ln() / HIGH.ln() * f64::from(STEPS)).round() as i32).clamp(-STEPS, STEPS))
}

/// A mode's preferences, each as its step (0 is the start's own).
#[derive(Clone, Debug, PartialEq)]
pub struct Preferences {
    pub walk: bool,
    steps: Vec<i32>,
}

impl Preferences {
    /// None set: the start exactly.
    pub fn none(walk: bool) -> Preferences {
        Preferences {
            walk,
            steps: vec![0; Self::names_of(walk).len()],
        }
    }

    fn names_of(walk: bool) -> &'static [&'static str] {
        if walk { &WALK } else { &BIKE }
    }

    /// This mode's preference names, in order.
    pub fn names(&self) -> &'static [&'static str] {
        Self::names_of(self.walk)
    }

    /// Preferences as a request sends them: an object of numbers. Refused in
    /// a rider's words: an unknown name, another mode's, or a value that
    /// isn't a number from 0.2 to 5. Rounding to a step isn't an error.
    pub fn from_value(walk: bool, v: &Value) -> Result<Preferences, String> {
        let mut out = Preferences::none(walk);
        let object = match v {
            Value::Null => return Ok(out),
            Value::Object(o) => o,
            _ => return Err("preferences is an object of numbers, like {\"parks\": 2}.".into()),
        };
        for (sent, value) in object {
            let name = current_name(sent);
            if name != sent
                && let Some(other) = object.get(name)
                && value.as_f64().and_then(step_of) != other.as_f64().and_then(step_of)
            {
                return Err(format!(
                    "{sent} is the old name of {name}, and they differ ({value} and {other}): send {name} alone."
                ));
            }
            let Some(i) = out.names().iter().position(|n| *n == name) else {
                return Err(if Self::names_of(!walk).contains(&name) {
                    format!("{sent} is a {} preference.", if walk { "bike" } else { "walking" })
                } else {
                    format!("There's no preference called {sent}.")
                });
            };
            let k = value.as_f64().and_then(step_of).ok_or_else(|| format!("{sent} is a number from 0.2 to 5."))?;
            out.steps[i] = k;
        }
        Ok(out)
    }

    /// The same from JSON text (the CLI's and bench's `--preferences`).
    pub fn parse(walk: bool, json: &str) -> anyhow::Result<Preferences> {
        let v: Value = serde_json::from_str(json).map_err(|e| anyhow::anyhow!("Couldn't read those preferences: {e}"))?;
        Preferences::from_value(walk, &v).map_err(|e| anyhow::anyhow!(e))
    }

    /// Whether every preference is the start's.
    pub fn is_empty(&self) -> bool {
        self.steps.iter().all(|&k| k == 0)
    }

    /// Whether every preference but `hills` is the start's: a built-in with
    /// only a hill setting stays a built-in (design notes 2.4).
    pub fn only_hills(&self) -> bool {
        self.names().iter().zip(&self.steps).all(|(n, &k)| k == 0 || *n == "hills")
    }

    /// A preference's step, 0 for one this mode doesn't have.
    pub fn step(&self, name: &str) -> i32 {
        self.names().iter().position(|n| *n == name).map_or(0, |i| self.steps[i])
    }

    /// A preference's value, as used.
    pub fn get(&self, name: &str) -> f64 {
        step_value(self.step(name))
    }

    /// Set one, by its step (benches and tests).
    pub fn with_step(mut self, name: &str, k: i32) -> Preferences {
        if let Some(i) = self.names().iter().position(|n| *n == name) {
            self.steps[i] = k.clamp(-STEPS, STEPS);
        }
        self
    }

    /// Every preference of the mode as used, rounded to three decimals: what
    /// the answer echoes.
    pub fn echo(&self) -> Value {
        let mut m = Map::new();
        for (name, &k) in self.names().iter().zip(&self.steps) {
            m.insert((*name).into(), json!((step_value(k) * 1000.0).round() / 1000.0));
        }
        // Each old name beside its new one, deprecated (#150).
        for (old, now) in OLD_NAMES {
            if let Some(v) = m.get(now).cloned() {
                m.insert(old.into(), v);
            }
        }
        Value::Object(m)
    }

    /// The profile's id, for a client's cache key beside the version and the
    /// map's builtAt: `p2-` and FNV-1a over the mode, the start and every
    /// preference's step. A built-in with none has one too.
    pub fn id(&self, start: &str) -> String {
        let mut text = format!("p2|{}|{start}", if self.walk { "walk" } else { "bike" });
        for (name, k) in self.names().iter().zip(&self.steps) {
            // Hashed under its name before #150, so a profile keeps its id.
            let name = if *name == "vibrant" { "lively" } else { name };
            text.push_str(&format!("|{name}={k}"));
        }
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in text.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        format!("p2-{h:016x}")
    }

    /// The preferences on a start's model (a built-in, or a blank; no
    /// modifiers yet). `label` names the start for a rider ("Direct").
    /// Refused: a preference the start doesn't price (Direct's crossings,
    /// Explore's turns), or any on Scofflaw.
    pub fn apply(&self, start: &Params, label: &str) -> Result<Params, String> {
        if start.foot != self.walk {
            return Err("Those preferences are for another mode.".into());
        }
        if self.is_empty() {
            return Ok(start.clone());
        }
        let f = |name: &str| self.get(name) as f32;
        // Scofflaw takes hills and alleys (its alley price), as v1 let
        // Alleycat's riders set them; nothing else yet.
        if start.alleycat {
            if self.names().iter().any(|n| !matches!(*n, "hills" | "alleys") && self.step(n) != 0) {
                return Err("Scofflaw takes only hills and alleys.".into());
            }
            let mut p = start.clone();
            p.alleycat_alley *= f("alleys");
            let (hills, strength) = hills(self.get("hills"));
            if hills != "any" {
                p.hills = hills.into();
                p.hills_strength = strength;
            }
            p.custom = true;
            return Ok(p);
        }
        let walk = self.walk;
        let mut p = start.clone();
        let unpriced = |name: &str| format!("{label} doesn't price {name}, so there's nothing to turn up or down. Start from blank to set {name}.");
        for name in ["primary", "secondary", "tertiary", "residential", "service", "cycleways", "paths", "steps"] {
            for &c in classes(name, walk) {
                p.class_dials[c as usize] *= f(name);
            }
        }
        p.class_dials[ALLEY] *= f("alleys");
        debug_assert_eq!(p.class_dials.len(), CLASS_DIALS);
        if !walk {
            p.fast_road_factor *= f("fastRoads");
        }
        p.park_factor *= f("parks");
        p.vibrant_factor *= f("vibrant");
        p.sight_factor *= f("sights");
        // More busy riding (or walking beside busy streets): their factor up;
        // a moderate street, or a busy one on a vibrant block, at half strength.
        let busy = f("busy");
        if walk {
            p.beside_busy_factor *= busy;
            p.vibrant_busy_factor *= busy.sqrt();
        } else {
            p.busy_factor *= busy;
            p.moderate_factor *= busy.sqrt();
        }
        // More crossings: their prices down.
        let crossings = f("crossings");
        if crossings != 1.0 {
            let prices: Vec<&mut f32> = if walk {
                vec![&mut p.cross_busy, &mut p.cross_moderate]
            } else {
                vec![
                    &mut p.cross_busy,
                    &mut p.cross_busy_light,
                    &mut p.left_across_busy,
                    &mut p.left_across_busy_light,
                    &mut p.enter_busy,
                    &mut p.through_busy,
                    &mut p.through_busy_light,
                    &mut p.cross_moderate,
                ]
            };
            if prices.iter().all(|c| **c == 0.0) {
                return Err(unpriced("crossings"));
            }
            for c in prices {
                *c /= crossings;
            }
        }
        // More turns: their prices down.
        let turns = f("turns");
        if !walk && turns != 1.0 {
            if !p.turns || [p.right, p.left, p.sharp_extra].iter().all(|&c| c == 0.0) {
                return Err(unpriced("turns"));
            }
            p.right /= turns;
            p.left /= turns;
            p.sharp_extra /= turns;
        }
        // More detour: the distance influence down, and the detour cap's
        // allowance over Direct up. A bike profile without a cap gets Safer's
        // when the rider tightens it (CUSTOM-VIBES.md).
        let detour = f("detour");
        p.distance_influence /= detour;
        if !walk && (start.detour_cap > 0.0 || detour < 1.0) {
            let (cap, extra) = if start.detour_cap > 0.0 {
                (start.detour_cap, start.detour_extra_m)
            } else {
                (SAFER_CAP, SAFER_CAP_EXTRA_M)
            };
            p.detour_cap = 1.0 + (cap - 1.0) * detour;
            p.detour_extra_m = extra * detour;
        }
        if walk {
            // More sidewalks: a side mapped without one dearer.
            p.absent_side_factor = 1.0 + (start.absent_side_factor - 1.0) * f("sidewalks");
        }
        let (hills, strength) = hills(self.get("hills"));
        if hills != "any" {
            p.hills = hills.into();
            p.hills_strength = strength;
        }
        p.custom = true;
        Ok(p)
    }
}

/// Preferences as JSON text on a model (the CLI's and benches'
/// `--preferences`): parsed for the model's mode and applied, `label`
/// naming it.
pub fn on(base: &Params, label: &str, json: &str) -> anyhow::Result<Params> {
    Preferences::parse(base.foot, json)?.apply(base, label).map_err(|e| anyhow::anyhow!(e))
}

/// Safer's detour cap, for a bike profile without one that's tightened.
const SAFER_CAP: f32 = 2.0;
const SAFER_CAP_EXTRA_M: f32 = 25_000.0;

/// The `hills` preference as the model's setting (profiles.md section 5):
/// below 1 avoids climbs, with strength 2·log₅(1/d) (0.2 is the bike's
/// avoid at strength 2, 0.45 strength 1); above 1 seeks them, strength
/// log₅(d) (5 is today's seek); 1 is any.
pub fn hills(d: f64) -> (&'static str, f32) {
    if (d - 1.0).abs() < 1e-9 {
        ("any", 1.0)
    } else if d < 1.0 {
        ("avoid", (2.0 * (1.0 / d).ln() / HIGH.ln()) as f32)
    } else {
        ("seek", (d.ln() / HIGH.ln()) as f32)
    }
}

/// A mode's built-in profiles on v2, and the model each is (naming.md).
pub fn builtin_ids(mode: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    // (v2 id, model, what a rider sees)
    match mode {
        "bike" => &[
            ("safer", "safer", "Safer"),
            ("direct", "direct", "Direct"),
            ("explore", "explore", "Explore"),
            ("scofflaw", "scofflaw", "Scofflaw"),
            ("blank", "bike-blank", "Blank"),
        ],
        "walk" => &[
            ("chill", "walk-chill", "Chill"),
            ("direct", "walk-direct", "Direct"),
            ("explore", "walk-explore", "Explore"),
            ("blank", "walk-blank", "Blank"),
        ],
        "car" => &[
            ("fastest", "car", "Fastest"),
            ("no-highways", "car-no-highways", "Avoid highways"),
            ("fewer-turns", "car-fewer-turns", "Fewer turns"),
        ],
        _ => &[],
    }
}

/// The facts about this rider on v2 (profiles.md section 5): sent with every
/// request, never saved in a profile.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Modifiers {
    pub new_rider: bool,
    pub cargo: bool,
    pub step_free: bool,
}

/// A request's mode, profile, preferences and modifiers, resolved.
#[derive(Clone, Debug)]
pub struct Resolved {
    /// bike, walk or car.
    pub mode: &'static str,
    /// The start: a built-in's v2 id, or blank.
    pub start: &'static str,
    pub preferences: Preferences,
    pub params: Params,
}

impl Resolved {
    /// What the answer echoes, without its estimate.
    pub fn echo(&self) -> Value {
        let mut out = json!({"start": self.start, "id": self.preferences.id(self.start)});
        if self.mode != "car" {
            out["preferences"] = self.preferences.echo();
        } else {
            out["preferences"] = json!({});
        }
        out
    }
}

/// The start's model: a built-in's (by its v2 id) or a blank. Refused in a
/// rider's words: no such mode, or no such profile for it.
pub fn start(mode: &str, profile: Option<&str>) -> Result<(&'static str, &'static str, Params), String> {
    let ids = builtin_ids(mode);
    if ids.is_empty() {
        return Err(format!("There's no {mode} mode."));
    }
    let wanted = profile.unwrap_or(ids[0].0);
    let Some(&(id, model, _)) = ids.iter().find(|(id, _, _)| *id == wanted) else {
        let whose = match mode {
            "bike" => "bikes",
            "walk" => "walks",
            _ => "drives",
        };
        return Err(format!("There's no profile called {wanted} for {whose}."));
    };
    let mode: &'static str = match mode {
        "bike" => "bike",
        "walk" => "walk",
        _ => "car",
    };
    Params::builtin(model, None).map(|p| (mode, id, p)).map_err(|e| e.to_string())
}

/// The rest of a request's model from its start's: the preferences, then
/// the modifiers. A new rider's rule shapes Safer and every custom profile
/// (built-in Direct and Explore keep their own secondary roads, as on v1);
/// cargo is a bike's, Scofflaw aside; step-free a walker's. Drives take
/// neither preferences nor modifiers yet.
pub fn finish(mode: &'static str, start: &'static str, base: &Params, preferences: Preferences, modifiers: Modifiers) -> Result<Resolved, String> {
    if mode == "car" {
        if !preferences.is_empty() {
            return Err("Drives take no preferences yet.".into());
        }
        return Ok(Resolved {
            mode,
            start,
            preferences,
            params: base.clone(),
        });
    }
    let label = builtin_ids(mode).iter().find(|(id, _, _)| *id == start).map_or(start, |(_, _, label)| label);
    // A built-in with only `hills` set is the built-in with a hill setting,
    // resolved and searched exactly as before custom profiles: the same
    // estimates and the same work limits (one-api.md 2.4).
    let custom = start == "blank" || !preferences.only_hills();
    let mut p = if custom {
        preferences.apply(base, label)?
    } else {
        let mut p = base.clone();
        let (hills, strength) = hills(preferences.get("hills"));
        if hills != "any" {
            p.hills = hills.into();
            p.hills_strength = strength;
        }
        p
    };
    let walk = mode == "walk";
    p.new_rider = !walk && modifiers.new_rider && (start == "safer" || custom) && !p.alleycat;
    p.cargo = !walk && !p.alleycat && modifiers.cargo;
    p.step_free = walk && modifiers.step_free;
    p.custom = custom;
    Ok(Resolved {
        mode,
        start,
        preferences,
        params: p,
    })
}

/// `start` and `finish` together, for the CLI and tests.
pub fn resolve(mode: &str, profile: Option<&str>, preferences: Option<&Value>, modifiers: Modifiers) -> Result<Resolved, String> {
    let (mode, start, base) = self::start(mode, profile)?;
    let prefs = match preferences {
        Some(v) => Preferences::from_value(mode == "walk", v)?,
        None => Preferences::none(mode == "walk"),
    };
    finish(mode, start, &base, prefs, modifiers)
}

/// The landmark set that bounds a model with preferences best: the least λ
/// among the sets it can use (`cost::lowering`, the start's own set first,
/// at λ 1 for preferences that only raise costs). The divisor includes the
/// modifiers, as `landmarks::pick`'s.
pub fn pick_set(sets: &[std::sync::Arc<crate::landmarks::Landmarks>], p: &Params) -> Option<(std::sync::Arc<crate::landmarks::Landmarks>, f32)> {
    let mut best: Option<(std::sync::Arc<crate::landmarks::Landmarks>, f32)> = None;
    for set in sets {
        // A set on a map whose areas predate #128 bounds any sight factor
        // and either vibrant count exactly (`Landmarks::plain_areas`).
        let own;
        let params = if set.plain_areas && (set.params.sight_factor != p.sight_factor || set.params.places_vibrant != p.places_vibrant) {
            own = Params {
                sight_factor: p.sight_factor,
                places_vibrant: p.places_vibrant,
                ..set.params.clone()
            };
            &own
        } else {
            &set.params
        };
        if let Some(l) = cost::lowering(params, p, false)
            && best.as_ref().is_none_or(|(_, b)| l < *b)
        {
            best = Some((set.clone(), l));
        }
    }
    best
}

/// The same for regional tiles, whose bound includes turns and crossings.
pub fn pick_tiles(catalogs: &[std::sync::Arc<crate::landmark_tiles::Catalog>], p: &Params) -> Option<(std::sync::Arc<crate::landmark_tiles::Catalog>, f32)> {
    if p.foot && p.sides {
        return None;
    }
    let mut best: Option<(std::sync::Arc<crate::landmark_tiles::Catalog>, f32)> = None;
    for c in catalogs {
        if let Some(l) = cost::lowering(&c.params, p, true)
            && best.as_ref().is_none_or(|(_, b)| l < *b)
        {
            best = Some((c.clone(), l));
        }
    }
    best
}

#[cfg(test)]
#[path = "preferences_tests.rs"]
mod tests;
