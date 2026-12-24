//! Custom profiles: a mode, a starting template (blank or a built-in profile),
//! the rider preferences on it,
//! and the modifiers on top.
//!
//! A preference is a multiplier on what the start already charges for one
//! family of streets or prices, from 0.2 to 5 in 32 logarithmic steps, 1
//! being the start exactly. Every preference reads the same
//! way: up means more of that family in the route (its stretches cheaper,
//! its prices lower), down means less. Nothing is ever banned.
//!
//! A hierarchy bound worked out under a model S bounds a model
//! T's costs when divided by λ, the most T can make any cost cheaper than S
//! does (`cost::lowering`): preferences that only raise costs keep the
//! start's estimate at full strength.

use crate::cost::{ALLEY, CLASS_DIALS, Params};
use crate::graph;
use crate::kinds::RoadClass;
use serde_json::{Map, Value, json};

/// The lowest and highest a preference can be.
pub const LOW: f64 = 0.2;
pub const HIGH: f64 = 5.0;
/// Steps either side of 1: 0.2 to 5 is 32 steps of 5^(1/16), about 1.106.
pub const STEPS: i32 = 16;

/// Deprecated legacy preference aliases still accepted silently on input during
/// 3.5.x (removed from `/v1/health` `modes.*.renamed` in 3.5.0; slated for
/// removal in 4.0.0).
pub const OLD_NAMES: [(&str, &str); 1] = [("lively", "vibrant")];

/// A preference's name now, for its name or an old one.
pub fn current_name(name: &str) -> &str {
    OLD_NAMES.iter().find(|(old, _)| *old == name).map_or(name, |(_, now)| now)
}

/// The travel mode a set of preferences belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Bike,
    Walk,
    Car,
}

impl Mode {
    /// The mode's wire name (`"bike"`, `"walk"`, `"car"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Bike => "bike",
            Mode::Walk => "walk",
            Mode::Car => "car",
        }
    }

    /// The mode for a wire name (`"bike"`, `"walk"`, `"car"`).
    pub fn from_name(mode: &str) -> Option<Mode> {
        match mode {
            "bike" => Some(Mode::Bike),
            "walk" => Some(Mode::Walk),
            "car" => Some(Mode::Car),
            _ => None,
        }
    }

    /// The mode a model belongs to.
    pub fn of(p: &Params) -> Mode {
        if p.is_car() {
            Mode::Car
        } else if p.foot {
            Mode::Walk
        } else {
            Mode::Bike
        }
    }
}

/// Whether a key names a preference of any mode, by any of its names.
pub fn is_name(name: &str) -> bool {
    let name = current_name(name);
    BIKE.contains(&name) || WALK.contains(&name) || CAR.contains(&name)
}

/// By bike, in the order health and the echo give them.
pub const BIKE: [&str; 23] = [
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
    "indie",
    "nightlife",
    "food",
    "culture",
    "waterfront",
    "sights",
    "busy",
    "crossings",
    "turns",
    "detour",
    "hills",
];

/// On foot.
pub const WALK: [&str; 21] = [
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
    "indie",
    "nightlife",
    "food",
    "culture",
    "waterfront",
    "sights",
    "busy",
    "crossings",
    "detour",
    "sidewalks",
    "hills",
];

/// By car, in the order health and the echo give them.
pub const CAR: [&str; 11] = [
    "motorways",
    "trunks",
    "primary",
    "secondary",
    "tertiary",
    "residential",
    "service",
    "tolls",
    "ferries",
    "turns",
    "detour",
];

/// Priority multiplier for the `avoidTolls` driving modifier (20× cost; never
/// bans a toll-only bridge).
pub const AVOID_TOLLS_FACTOR: f32 = 0.05;
/// Priority multiplier for the `avoidFerries` driving modifier (20× cost; never
/// bans a ferry-only island).
pub const AVOID_FERRIES_FACTOR: f32 = 0.05;

/// The road classes each road-type preference scales, by mode.
pub(crate) fn classes(name: &str, mode: Mode) -> &'static [RoadClass] {
    use RoadClass::*;
    match (name, mode) {
        ("motorways", Mode::Car) => &[Motorway],
        ("trunks", Mode::Car) => &[Trunk],
        ("primary", Mode::Car) => &[Primary],
        ("primary", _) => &[Primary, Trunk],
        ("secondary", _) => &[Secondary],
        ("tertiary", _) => &[Tertiary],
        ("residential", _) => &[Residential, Unclassified, LivingStreet, Road],
        ("service", _) => &[Service],
        ("cycleways", Mode::Bike) => &[Cycleway],
        ("paths", Mode::Bike) => &[Footway, Path, Pedestrian, Track, Bridleway],
        // A cycleway is a path to a walker.
        ("paths", Mode::Walk) => &[Footway, Path, Pedestrian, Cycleway, Track, Bridleway, Corridor],
        ("steps", Mode::Bike | Mode::Walk) => &[Steps],
        _ => &[],
    }
}

/// Road-class preference names that scale `Params::class_dials` for `mode`
/// (excluding `"alleys"`, which maps directly to `class_dials[ALLEY]`).
pub(crate) fn class_preference_names(mode: Mode) -> &'static [&'static str] {
    match mode {
        Mode::Car => &["motorways", "trunks", "primary", "secondary", "tertiary", "residential", "service"],
        Mode::Bike => &["primary", "secondary", "tertiary", "residential", "service", "cycleways", "paths", "steps"],
        Mode::Walk => &["primary", "secondary", "tertiary", "residential", "service", "paths", "steps"],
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
    pub mode: Mode,
    steps: Vec<i32>,
}

impl Preferences {
    /// None set: the start exactly.
    pub fn none(mode: Mode) -> Preferences {
        Preferences {
            mode,
            steps: vec![0; Self::names_of(mode).len()],
        }
    }

    fn names_of(mode: Mode) -> &'static [&'static str] {
        match mode {
            Mode::Bike => &BIKE,
            Mode::Walk => &WALK,
            Mode::Car => &CAR,
        }
    }

    /// This mode's preference names, in order.
    pub fn names(&self) -> &'static [&'static str] {
        Self::names_of(self.mode)
    }

    /// Preferences as a request sends them: an object of numbers. Refused in
    /// a rider's words: an unknown name, another mode's, or a value that
    /// isn't a number from 0.2 to 5. Rounding to a step isn't an error.
    pub fn from_value(mode: Mode, v: &Value) -> Result<Preferences, String> {
        let mut out = Preferences::none(mode);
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
                let owner: Vec<&str> = [(Mode::Bike, "bike"), (Mode::Walk, "walking"), (Mode::Car, "driving")]
                    .into_iter()
                    .filter(|(m, _)| *m != mode && Self::names_of(*m).contains(&name))
                    .map(|(_, label)| label)
                    .collect();
                return Err(match owner.as_slice() {
                    [only] => format!("{sent} is a {only} preference."),
                    [a, b] => format!("{sent} is a {a} and {b} preference."),
                    _ => format!("There's no preference called {sent}."),
                });
            };
            let k = value.as_f64().and_then(step_of).ok_or_else(|| format!("{sent} is a number from 0.2 to 5."))?;
            out.steps[i] = k;
        }
        Ok(out)
    }

    /// The same from JSON text (the CLI's and bench's `--preferences`).
    pub fn parse(mode: Mode, json: &str) -> anyhow::Result<Preferences> {
        let v: Value = serde_json::from_str(json).map_err(|e| anyhow::anyhow!("Couldn't read those preferences: {e}"))?;
        Preferences::from_value(mode, &v).map_err(|e| anyhow::anyhow!(e))
    }

    /// Whether every preference is the start's.
    pub fn is_empty(&self) -> bool {
        self.steps.iter().all(|&k| k == 0)
    }

    /// Whether every preference but `hills` matches the start: a built-in with
    /// only a hill adjustment stays classified as a built-in.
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
        Value::Object(m)
    }

    /// The profile's id, for a client's cache key beside the version and the
    /// map's builtAt: `p2-` and FNV-1a over the mode, the start and every
    /// preference's step. A built-in with none has one too.
    pub fn id(&self, start: &str) -> String {
        self.id_with_character(start, &[])
    }

    /// Profile id incorporating optional custom `.char` channel steps (sorted by name).
    pub fn id_with_character(&self, start: &str, custom_char: &[(String, i32)]) -> String {
        let mut text = format!("p2|{}|{start}", self.mode.as_str());
        for (name, k) in self.names().iter().zip(&self.steps) {
            // New 3.5.0 character dials are omitted when neutral (0) so existing
            // profile ids remain stable.
            if *k == 0 && matches!(*name, "indie" | "nightlife" | "food" | "culture" | "waterfront") {
                continue;
            }
            // Hashed under its legacy name so a profile keeps its id.
            let name = if *name == "vibrant" { "lively" } else { name };
            text.push_str(&format!("|{name}={k}"));
        }
        for (name, k) in custom_char {
            if *k != 0 {
                text.push_str(&format!("|char:{name}={k}"));
            }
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
    /// Fastest's turns/detour), or any on Scofflaw besides hills and alleys.
    pub fn apply(&self, start: &Params, label: &str) -> Result<Params, String> {
        if Mode::of(start) != self.mode {
            return Err("Those preferences are for another mode.".into());
        }
        if self.is_empty() {
            return Ok(start.clone());
        }
        let f = |name: &str| self.get(name) as f32;
        let unpriced = |name: &str| format!("{label} doesn't price {name}, so there's nothing to turn up or down. Start from blank to set {name}.");
        if self.mode == Mode::Car {
            let mut p = start.clone();
            for name in ["motorways", "trunks", "primary", "secondary", "tertiary", "residential", "service"] {
                for &c in classes(name, Mode::Car) {
                    p.class_dials[c as usize] *= f(name);
                }
            }
            p.car_toll_priority *= f("tolls");
            p.car_ferry_priority *= f("ferries");
            // More turns: turn prices down.
            let turns = f("turns");
            if turns != 1.0 {
                if [p.car_turn_extra, p.car_turn_per_km, p.car_bend_extra].iter().all(|&c| c == 0.0) {
                    return Err(unpriced("turns"));
                }
                p.car_turn_extra /= turns;
                p.car_turn_per_km /= turns;
                p.car_turn_max /= turns;
                p.car_bend_extra /= turns;
            }
            // More detour: distance influence down.
            let detour = f("detour");
            if detour != 1.0 {
                if p.distance_influence == 0.0 {
                    return Err(unpriced("detour"));
                }
                p.distance_influence /= detour;
            }
            p.custom = true;
            return Ok(p);
        }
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
        let walk = self.mode == Mode::Walk;
        let mut p = start.clone();
        for name in ["primary", "secondary", "tertiary", "residential", "service", "cycleways", "paths", "steps"] {
            for &c in classes(name, self.mode) {
                p.class_dials[c as usize] *= f(name);
            }
        }
        p.class_dials[ALLEY] *= f("alleys");
        debug_assert_eq!(p.class_dials.len(), CLASS_DIALS);
        if !walk {
            p.fast_road_factor *= f("fastRoads");
        }
        p.park_factor *= f("parks");
        p.char_factors[graph::CH_VIBRANT] *= f("vibrant");
        p.char_factors[graph::CH_INDIE] *= f("indie");
        p.char_factors[graph::CH_NIGHTLIFE] *= f("nightlife");
        p.char_factors[graph::CH_FOOD] *= f("food");
        p.char_factors[graph::CH_CULTURE] *= f("culture");
        p.char_factors[graph::CH_WATERFRONT] *= f("waterfront");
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
        // when the rider tightens it.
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
    Preferences::parse(Mode::of(base), json)?.apply(base, label).map_err(|e| anyhow::anyhow!(e))
}

/// Safer's detour cap, for a bike profile without one that's tightened.
const SAFER_CAP: f32 = 2.0;
const SAFER_CAP_EXTRA_M: f32 = 25_000.0;

/// The `hills` preference as the model's setting:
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

/// A mode's built-in profiles on v2, and the model each is.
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
            ("blank", "car-blank", "Blank"),
        ],
        _ => &[],
    }
}

/// The facts about this rider or drive on v2: sent with every
/// request, never saved in a profile.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Modifiers {
    pub new_rider: bool,
    pub cargo: bool,
    pub step_free: bool,
    pub avoid_tolls: bool,
    pub avoid_ferries: bool,
}

impl Modifiers {
    /// Reject modifiers that belong to another travel mode.
    pub fn validate(&self, mode: &str) -> Result<(), &'static str> {
        match mode {
            "bike" => {
                if self.step_free {
                    return Err("stepFree is a walking modifier.");
                }
                if self.avoid_tolls {
                    return Err("avoidTolls is a driving modifier.");
                }
                if self.avoid_ferries {
                    return Err("avoidFerries is a driving modifier.");
                }
            }
            "walk" => {
                if self.new_rider {
                    return Err("newRider is a bike modifier.");
                }
                if self.cargo {
                    return Err("cargo is a bike modifier.");
                }
                if self.avoid_tolls {
                    return Err("avoidTolls is a driving modifier.");
                }
                if self.avoid_ferries {
                    return Err("avoidFerries is a driving modifier.");
                }
            }
            "car" => {
                if self.new_rider {
                    return Err("newRider is a bike modifier.");
                }
                if self.cargo {
                    return Err("cargo is a bike modifier.");
                }
                if self.step_free {
                    return Err("stepFree is a walking modifier.");
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// A request's mode, profile, preferences, custom character channels, and modifiers, resolved.
#[derive(Clone, Debug)]
pub struct Resolved {
    /// bike, walk or car.
    pub mode: &'static str,
    /// The start: a built-in's v2 id, or blank.
    pub start: &'static str,
    pub preferences: Preferences,
    /// Validated custom `.char` channels requested by the caller: sorted `(name, step)`.
    pub custom_char: Vec<(String, i32)>,
    pub modifiers: Modifiers,
    pub params: Params,
}

impl Resolved {
    /// Applies validated custom `.char` channel steps (`(name, step)` sorted by
    /// name) onto this resolved choice. Rejects `car` and `scofflaw`.
    pub fn apply_custom_character(&mut self, mut entries: Vec<(String, i32)>) -> Result<(), String> {
        if self.mode == "car" {
            return Err("character is for trips by bike and on foot.".into());
        }
        if self.params.alleycat {
            return Err("Scofflaw doesn't take custom character channels.".into());
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        self.custom_char = entries;
        self.params.custom_char = self
            .custom_char
            .iter()
            .filter(|(_, k)| *k != 0)
            .map(|(name, k)| (name.clone(), step_value(*k) as f32))
            .collect();
        if !self.params.custom_char.is_empty() {
            self.params.custom = true;
            if self.mode == "bike" && self.modifiers.new_rider && !self.params.alleycat {
                self.params.new_rider = true;
            }
        }
        Ok(())
    }

    /// Whether any custom `.char` channel has a non-neutral multiplier (`step != 0`).
    pub fn has_non_neutral_character(&self) -> bool {
        self.custom_char.iter().any(|(_, k)| *k != 0)
    }

    /// What the answer echoes, without its estimate.
    pub fn echo(&self) -> Value {
        let mut out = json!({
            "start": self.start,
            "id": self.preferences.id_with_character(self.start, &self.custom_char),
            "preferences": self.preferences.echo(),
        });
        if !self.custom_char.is_empty() {
            let mut m = Map::new();
            for (name, k) in &self.custom_char {
                m.insert(name.clone(), json!((step_value(*k) * 1000.0).round() / 1000.0));
            }
            out["character"] = Value::Object(m);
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
/// cargo is a bike's, Scofflaw aside; step-free a walker's; avoidTolls and
/// avoidFerries a drive's.
pub fn finish(mode: &'static str, start: &'static str, base: &Params, preferences: Preferences, modifiers: Modifiers) -> Result<Resolved, String> {
    let label = builtin_ids(mode).iter().find(|(id, _, _)| *id == start).map_or(start, |(_, _, label)| label);
    if mode == "car" {
        let custom = start == "blank" || !preferences.is_empty();
        let mut p = if custom { preferences.apply(base, label)? } else { base.clone() };
        if modifiers.avoid_tolls {
            p.car_toll_priority *= AVOID_TOLLS_FACTOR;
        }
        if modifiers.avoid_ferries {
            p.car_ferry_priority *= AVOID_FERRIES_FACTOR;
        }
        p.custom = custom;
        return Ok(Resolved {
            mode,
            start,
            preferences,
            custom_char: Vec::new(),
            modifiers,
            params: p,
        });
    }
    // A built-in with only `hills` set is the built-in with a hill setting,
    // resolved and searched exactly as before custom profiles: the same
    // estimates and the same work limits.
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
        custom_char: Vec::new(),
        modifiers,
        params: p,
    })
}

/// `start` and `finish` together, for the CLI and tests.
pub fn resolve(mode: &str, profile: Option<&str>, preferences: Option<&Value>, modifiers: Modifiers) -> Result<Resolved, String> {
    let (mode, start, base) = self::start(mode, profile)?;
    let m = Mode::from_name(mode).expect("start returns a known mode");
    let prefs = match preferences {
        Some(v) => Preferences::from_value(m, v)?,
        None => Preferences::none(m),
    };
    finish(mode, start, &base, prefs, modifiers)
}

#[cfg(test)]
#[path = "preferences_tests.rs"]
mod tests;
