//! Cues on a trip's turn steps (#41; docs/API.md, "Cues"). Asked for with
//! `cues`, a left or right can say which opening it is on its side
//! (`ordinal`: `sidewinder_core::cues`), and the place standing at its
//! corner (`landmark`), from the places along the route: one read of the
//! server's places source a request (plus one uncapped check if a dense route
//! hits the read cap), and none without one.
//!
//! A landmark is given only where it's sure, since a wrong corner is worse
//! than none: within `NEAR_M` of the junction (to the place's outline
//! where it has one); no other corner within `CLEAR_M` of it (the previous
//! step's junction, the corners passed since, and those straight on); not
//! the same sign as a place passed earlier in the step (two FamilyMarts a
//! block apart); and seen from the street as best the data can say: a kind
//! known by its sign or its building (`SIGNS`), or a chain of a known kind, never clutter
//! (`CLUTTER`), open, and of some quality. Of several, the one with a sign
//! first, then on the turn's side of the street, then before the junction,
//! then the most prominent, then the nearest.

use crate::pass_places::{Fitter, Outline};
use crate::place_source::{AlongAsk, Passable, PlaceFilter, PlaceSource};
use crate::{App, Problem};
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::cues::{self, Ordinal};
use sidewinder_core::geo::{haversine, longitude_delta};

/// What a request asks its turn steps to say.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Cue {
    /// Which opening on its side: "the 2nd left".
    Ordinal,
    /// The place at its corner: "at the FamilyMart".
    Landmark,
}

/// The cues asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cues {
    pub ordinal: bool,
    pub landmark: bool,
}

impl Cues {
    pub const NONE: Cues = Cues {
        ordinal: false,
        landmark: false,
    };

    pub fn of(asked: &[Cue]) -> Cues {
        Cues {
            ordinal: asked.contains(&Cue::Ordinal),
            landmark: asked.contains(&Cue::Landmark),
        }
    }

    pub fn any(self) -> bool {
        self.ordinal || self.landmark
    }
}

/// Refused before any search: cues on a drive.
pub(crate) fn refuse(car: bool, cues: Cues) -> Result<(), Problem> {
    if car && cues.any() {
        return Err(Problem::bad("Cues are for trips by bike and on foot."));
    }
    Ok(())
}

/// A landmark stands within this of its junction (metres), measured to the
/// place's outline where the source has one.
pub const NEAR_M: f64 = 25.0;
/// No other corner within this of a landmark (metres): in a grid of short
/// blocks, a shop near two corners marks neither.
pub const CLEAR_M: f64 = 40.0;
/// A landmark's quality floor, where the source has quality: a chain,
/// capped at 2, still qualifies.
const MIN_QUALITY: f64 = 2.0;
/// Places read along a route: about one every this many metres of line, at
/// least `MIN_READ` and at most `MAX_READ` (the read's bins spread a
/// longer list along the line).
const READ_EVERY_M: f64 = 5.0;
const MIN_READ: usize = 100;
const MAX_READ: usize = 20_000;
/// Two chains' names sharing their first this many characters are one sign
/// ("FamilyMart Shibuya" and "FamilyMart Dogenzaka").
const SAME_SIGN_CHARS: usize = 4;

/// Kinds known by their sign or their building, by the places index's
/// category ids (with Overture's and OpenStreetMap's own where they differ,
/// for a places file): convenience stores, police, banks, post offices,
/// pharmacies, petrol stations, supermarkets, stations, schools, places of
/// worship, hospitals, hotels, museums, town halls, libraries, fire
/// stations, department stores, malls, cinemas and theatres.
const SIGNS: [&str; 48] = [
    "convenience",
    "convenience_store",
    "police",
    "police_station",
    "bank",
    "bank_or_credit_union",
    "credit_union",
    "post_office",
    "pharmacy",
    "pharmacy_and_drug_store",
    "drugstore",
    "chemist",
    "gas_station",
    "fueling_station",
    "fuel",
    "supermarket",
    "grocery_store",
    "train_station",
    "transit_station",
    "rail_facility_or_service",
    "station",
    "school",
    "elementary_school",
    "middle_school",
    "high_school",
    "university",
    "college_university",
    "place_of_learning",
    "place_of_worship",
    "buddhist_temple",
    "shinto_shrine",
    "church_cathedral",
    "mosque",
    "hospital",
    "hotel",
    "motel",
    "museum",
    "town_hall",
    "townhall",
    "library",
    "fire_station",
    "department_store",
    "shopping_mall",
    "mall",
    "cinema",
    "movie_theater",
    "theater",
    "theatre",
];

/// Never a landmark, chain or not: a car park, an ATM, a share dock, a
/// charger, a kiosk, a road or an area.
const CLUTTER: [&str; 14] = [
    "parking",
    "atm",
    "bike_rental",
    "bicycle_rental",
    "ev_charging",
    "charging_station",
    "kiosk",
    "storage",
    "utility",
    "road",
    "residential",
    "locality",
    "neighborhood",
    "unknown",
];

/// A turn step a landmark can be picked for (`shape`'s, with `cues.landmark`).
pub(crate) struct Corner {
    /// The step's index in the answer's steps.
    pub step: usize,
    pub sign: i32,
    /// Its words with no cue ("Turn sharp left").
    pub plain: String,
    /// Its way has no name: only then do its words change.
    pub unnamed: bool,
    /// Its ordinal, with the name `after` names.
    pub ordinal: Option<(Ordinal, String)>,
    pub at: [f64; 2],
    /// The direction ridden in on: radians, east 0, counterclockwise.
    pub heading: f64,
    pub left: bool,
    /// Other corners a landmark mustn't be near.
    pub corners: Vec<[f64; 2]>,
}

impl Corner {
    pub(crate) fn of(step: usize, sign: i32, plain: String, unnamed: bool, ordinal: Option<(Ordinal, String)>, turn: &cues::Turn) -> Corner {
        Corner {
            step,
            sign,
            plain,
            unnamed,
            ordinal,
            at: turn.at,
            heading: turn.heading,
            left: turn.left,
            corners: turn.corners.clone(),
        }
    }
}

/// A place read along the route, as a landmark's candidate.
struct Cand<'a> {
    p: &'a Passable,
    fitter: Fitter,
    /// A circle round it (its point, or its outline's bounding circle), for
    /// passing over it quickly at a corner far away.
    center: [f64; 2],
    radius: f64,
    /// 1: a kind with a sign; 2: a chain; None: never a landmark (still a
    /// sign a rider passes).
    tier: Option<u8>,
    chain: bool,
    prominence: Option<f64>,
    /// Metres along the line read, at its closest approach.
    at: f64,
    /// Its name, folded: what its sign says.
    sign: String,
}

/// A name as a sign reads, for comparing: lower case, letters and digits only.
fn fold(name: &str) -> String {
    name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Whether a row's `tags` hold `tag`.
fn tagged(row: &Value, tag: &str) -> bool {
    row["tags"].as_array().is_some_and(|t| t.iter().any(|x| x.as_str() == Some(tag)))
}

/// Whether a place is good enough to name: of the landmarks' least quality,
/// where the source has quality.
fn good_enough(p: &Passable) -> bool {
    p.scores.quality.is_none_or(|q| q >= MIN_QUALITY)
}

fn tier(row: &Value) -> Option<u8> {
    let cat = row["category"].as_str();
    if cat.is_some_and(|c| CLUTTER.contains(&c)) {
        return None;
    }
    // Its categories, and everything they sit under, are among its tags.
    if cat.is_some_and(|c| SIGNS.contains(&c))
        || row["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|t| SIGNS.contains(&t))
    {
        Some(1)
    } else if tagged(row, "chain") && cat.is_some() {
        // A chain of a kind the source knows: one of no known kind could be an office upstairs.
        Some(2)
    } else {
        None
    }
}

impl<'a> Cand<'a> {
    fn new(p: &'a Passable) -> Cand<'a> {
        let outline = p.outline.clone().and_then(|o| Outline::new(p.point, o));
        Cand {
            fitter: Fitter::new(p.point, outline.as_ref()),
            center: outline.as_ref().map_or(p.point, |o| o.center),
            radius: outline.as_ref().map_or(0.0, |o| o.radius),
            tier: tier(&p.row),
            chain: tagged(&p.row, "chain"),
            prominence: p.row["prominence"].as_f64(),
            at: p.row["at"].as_f64().unwrap_or(0.0),
            sign: fold(&p.name),
            p,
        }
    }

    /// Whether a rider would take the two for one sign.
    fn same_sign(&self, o: &Cand) -> bool {
        same_sign(&self.sign, self.chain, &o.sign, o.chain)
    }
}

/// Whether a rider would take two folded names for one sign.
fn same_sign(a: &str, a_chain: bool, b: &str, b_chain: bool) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let shared = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    a.starts_with(b) || b.starts_with(a) || (a_chain && b_chain && shared >= SAME_SIGN_CHARS)
}

/// A place along the route, as a sign a rider passes (used when the route read's
/// per-5 m cap could have dropped a same-sign place earlier in a step).
struct Passed {
    id: String,
    at: f64,
    chain: bool,
    sign: String,
}

impl Passed {
    fn of(p: &Passable) -> Passed {
        Passed {
            id: p.id.clone(),
            at: p.row["at"].as_f64().unwrap_or(0.0),
            chain: tagged(&p.row, "chain"),
            sign: fold(&p.name),
        }
    }
}

/// A landmark picked: the candidate, metres from the junction, on the left
/// of the street ridden in on, before the junction.
struct Picked {
    i: usize,
    distance: f64,
    left: bool,
    before: bool,
}

/// Where `p` stands from a junction at `at`, riding in on `heading`: (left, before).
fn placed(at: [f64; 2], heading: f64, p: [f64; 2]) -> (bool, bool) {
    let k = at[1].to_radians().cos();
    let (dx, dy) = (longitude_delta(at[0], p[0]) * k, p[1] - at[1]);
    let (hx, hy) = (heading.cos(), heading.sin());
    (hx * dy - hy * dx > 0.0, hx * dx + hy * dy < 0.0)
}

/// The landmark at a corner, if one is sure. `junction_at` and `start_at`
/// are metres along the line read at the turn's junction and at the step's
/// start (the previous step's junction). `extra`, when given, holds every
/// sign along the route without the per-5 m route read cap.
fn pick(c: &Corner, cands: &[Cand], extra: Option<&[Passed]>, junction_at: f64, start_at: f64) -> Option<Picked> {
    let mut best: Option<(Picked, (u8, u8, f64, f64))> = None;
    for (i, cand) in cands.iter().enumerate() {
        let Some(tier) = cand.tier else { continue };
        if haversine(cand.center, c.at) - cand.radius > NEAR_M + 1.0 {
            continue;
        }
        let distance = cand.fitter.to(c.at);
        // Too far, or a park or campus the junction is inside: on every side.
        if distance > NEAR_M || (distance == 0.0 && cand.p.outline.is_some()) {
            continue;
        }
        if c.corners.iter().any(|&q| cand.fitter.to(q) < CLEAR_M) {
            continue;
        }
        // The same sign passed earlier in the step stops a rider a block early.
        let repeated = cands
            .iter()
            .enumerate()
            .any(|(j, o)| j != i && o.at >= start_at - NEAR_M && o.at < junction_at - NEAR_M && cand.same_sign(o))
            || extra.is_some_and(|passed| {
                passed.iter().any(|o| {
                    o.id != cand.p.id && o.at >= start_at - NEAR_M && o.at < junction_at - NEAR_M && same_sign(&cand.sign, cand.chain, &o.sign, o.chain)
                })
            });
        if repeated {
            continue;
        }
        let (left, before) = placed(c.at, c.heading, cand.p.point);
        let place = u8::from(left != c.left) * 2 + u8::from(!before);
        // Lower is better: the most prominent first, places without prominence after.
        let key = (tier, place, cand.prominence.map_or(f64::INFINITY, |p| -p), distance);
        let better = best.as_ref().is_none_or(|(b, k)| {
            (key.0, key.1)
                .cmp(&(k.0, k.1))
                .then(key.2.total_cmp(&k.2))
                .then(key.3.total_cmp(&k.3))
                .then(cand.p.id.cmp(&cands[b.i].p.id))
                .is_lt()
        });
        if better {
            best = Some((Picked { i, distance, left, before }, key));
        }
    }
    best.map(|b| b.0)
}

/// Metres along a line at each of its points.
fn cumulative(line: &[[f64; 2]]) -> Vec<f64> {
    let mut out = Vec::with_capacity(line.len());
    out.push(0.0);
    for w in line.windows(2) {
        out.push(out[out.len() - 1] + haversine(w[0], w[1]));
    }
    out
}

/// A picked corner landmark, serialized directly on a turn step.
/// Fields are in alphabetical JSON key order for byte-identical output.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShapedLandmark {
    pub category: Value,
    pub category_label: Value,
    pub chain: bool,
    pub corner: &'static str,
    pub distance: i64,
    pub id: String,
    pub name: String,
    pub point: [f64; 2],
    pub side: &'static str,
}

/// What the landmarks' read came to.
#[derive(Default)]
pub(crate) struct Landmarks {
    /// `meta.places`' entry for the snapshot read, if any was.
    pub snapshot: Option<Value>,
    /// The credits of the places named.
    pub credits: Vec<Value>,
    /// The places couldn't be read: "busy" or "unavailable".
    pub error: Option<&'static str>,
}

impl Landmarks {
    /// Into an answer: `meta.places` (the snapshot read, beside any other),
    /// the credits, and `meta.placesError` when the read failed. Call once
    /// `meta` is set.
    pub(crate) fn answer(self, out: &mut Value) {
        let mut places: Vec<Value> = out["meta"]["places"].as_array().cloned().unwrap_or_default();
        if let Some(s) = self.snapshot
            && !places.contains(&s)
        {
            places.push(s);
        }
        out["meta"]["places"] = json!(places);
        if let Some(e) = self.error {
            out["meta"]["placesError"] = json!(e);
        }
        if let Some(credits) = out["attribution"].as_array_mut() {
            sidewinder_core::credit::merge(credits, &self.credits);
        }
    }

    /// Into a typed route answer's `meta` and `attribution`.
    pub(crate) fn apply(self, meta: &mut crate::shape::ShapedMeta<'_>, attribution: &mut crate::shape::Attribution) {
        let places = meta.places.get_or_insert_with(Vec::new);
        if let Some(s) = self.snapshot
            && !places.contains(&s)
        {
            places.push(s);
        }
        if let Some(e) = self.error {
            meta.places_error = Some(e);
        }
        attribution.merge(&self.credits);
    }
}

impl App {
    /// Adds a landmark to each of the answer's turn steps at `corners` that
    /// has a sure one, from one read of the server's places along its line
    /// (plus one uncapped check when a dense route hits the read cap).
    /// Nothing is read without corners or a places source.
    pub(crate) fn landmarks(&self, out: &mut Value, corners: &[Corner]) -> Landmarks {
        match &self.place_source {
            Some(source) => landmarks(source.as_ref(), out, corners),
            None => Landmarks::default(),
        }
    }

    /// Typed equivalent of `landmarks`, operating directly on the in-memory
    /// simplified `[lng, lat]` line and typed steps (works for polyline and
    /// GeoJSON geometry alike).
    pub(crate) fn landmarks_typed(&self, line: &[[f64; 2]], steps: &mut [crate::shape::ShapedStep], corners: &[Corner]) -> Landmarks {
        match &self.place_source {
            Some(source) => landmarks_typed(source.as_ref(), line, steps, corners),
            None => Landmarks::default(),
        }
    }
}

/// Core landmark selection shared by typed route answers and `Value`-based callers.
fn pick_landmarks(
    source: &dyn PlaceSource,
    line: &[[f64; 2]],
    step_from: impl Fn(usize) -> usize,
    corners: &[Corner],
) -> (Vec<(usize, ShapedLandmark, Option<String>)>, Landmarks) {
    let mut done = Landmarks::default();
    let mut picked = Vec::new();
    if corners.is_empty() || line.len() < 2 {
        return (picked, done);
    }
    let cum = cumulative(line);
    let length = cum[cum.len() - 1];
    let every = PlaceFilter::default();
    let limit = ((length / READ_EVERY_M) as usize).clamp(MIN_READ, MAX_READ);
    let ask = AlongAsk {
        corridor: NEAR_M,
        limit,
        filter: &every,
        exclude: &[],
        only: None,
    };
    let along = match source.along(line, &ask) {
        Ok(Some(a)) => a,
        Ok(None) => return (picked, done),
        Err(code) => {
            done.error = Some(code);
            return (picked, done);
        }
    };
    done.snapshot = Some(along.stamp);
    let found = match along.found {
        Ok(found) => found,
        Err(code) => {
            done.error = Some(code);
            return (picked, done);
        }
    };
    // Every place in the corridor is read (a sign is a sign whatever its
    // scores); the quality floor is the landmarks' own, where there's quality.
    let capped = limit < MAX_READ && found.places.len() >= limit;
    let cands: Vec<Cand> = found.places.iter().filter(|p| good_enough(p)).map(Cand::new).collect();
    let step_at = |i: usize| cum[step_from(i).min(cum.len() - 1)];
    enum Uncapped {
        Unread,
        Places(Vec<Passed>),
        Missing,
        Failed,
    }
    let mut uncapped = Uncapped::Unread;
    let mut sources = 0u64;
    for c in corners {
        let (start_at, junction_at) = (if c.step > 0 { step_at(c.step - 1) } else { 0.0 }, step_at(c.step));
        let Some(mut p) = pick(c, &cands, None, junction_at, start_at) else {
            continue;
        };
        if capped {
            if matches!(uncapped, Uncapped::Unread) {
                let full_ask = AlongAsk { limit: MAX_READ, ..ask };
                uncapped = match source.along(line, &full_ask) {
                    Ok(Some(a)) => match a.found {
                        Ok(full_found) => Uncapped::Places(full_found.places.iter().filter(|p| good_enough(p)).map(Passed::of).collect()),
                        Err(code) => {
                            done.error = Some(code);
                            Uncapped::Failed
                        }
                    },
                    Ok(None) => Uncapped::Missing,
                    Err(code) => {
                        done.error = Some(code);
                        Uncapped::Failed
                    }
                };
            }
            match &uncapped {
                Uncapped::Places(passed) => {
                    let Some(verified) = pick(c, &cands, Some(passed), junction_at, start_at) else {
                        continue;
                    };
                    p = verified;
                }
                Uncapped::Missing => {}
                Uncapped::Failed | Uncapped::Unread => continue,
            }
        }
        let cand = &cands[p.i];
        let row = &cand.p.row;
        let landmark = ShapedLandmark {
            id: cand.p.id.clone(),
            name: cand.p.name.clone(),
            category: row["category"].clone(),
            category_label: row["categoryLabel"].clone(),
            chain: cand.chain,
            point: [cand.p.point[0], cand.p.point[1]],
            distance: p.distance.round() as i64,
            side: if p.left { "left" } else { "right" },
            corner: if p.before { "before" } else { "after" },
        };
        let text = if c.unnamed {
            let ordinal = c.ordinal.as_ref();
            let after = ordinal.map_or("", |o| o.1.as_str());
            cues::text(c.sign, &c.plain, ordinal.map(|o| &o.0), after, Some(&cand.p.name))
        } else {
            None
        };
        picked.push((c.step, landmark, text));
        sources |= cand.p.sources;
    }
    if sources != 0 {
        done.credits = (found.credits)(sources);
    }
    (picked, done)
}

/// Typed landmark attachment: writes picked landmarks directly onto `steps`.
pub(crate) fn landmarks_typed(source: &dyn PlaceSource, line: &[[f64; 2]], steps: &mut [crate::shape::ShapedStep], corners: &[Corner]) -> Landmarks {
    let (picked, done) = pick_landmarks(source, line, |i| steps.get(i).map_or(0, |s| s.from), corners);
    for (step_idx, landmark, text) in picked {
        let step = &mut steps[step_idx];
        step.landmark = Some(landmark);
        if let Some(text) = text {
            step.text = text;
        }
    }
    done
}

/// `App::landmarks` from any places source.
pub(crate) fn landmarks(source: &dyn PlaceSource, out: &mut Value, corners: &[Corner]) -> Landmarks {
    if corners.is_empty() {
        return Landmarks::default();
    }
    let line: Vec<[f64; 2]> = out["geometry"]["coordinates"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| [c[0].as_f64().unwrap_or(0.0), c[1].as_f64().unwrap_or(0.0)])
        .collect();
    let (picked, done) = pick_landmarks(source, &line, |i| out["steps"][i]["from"].as_u64().unwrap_or(0) as usize, corners);
    for (step_idx, landmark, text) in picked {
        let step = &mut out["steps"][step_idx];
        step["landmark"] = serde_json::to_value(landmark).expect("landmark");
        if let Some(text) = text {
            step["text"] = json!(text);
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::place_list::PlaceList;
    use crate::place_source::PlaceSource;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // A grid at 38.6 N: metres east and north of (-90.25, 38.6).
    const KX: f64 = 1.0 / (111_320.0 * 0.78152);
    const KY: f64 = 1.0 / 110_540.0;
    fn pt(x: f64, y: f64) -> [f64; 2] {
        [-90.25 + x * KX, 38.6 + y * KY]
    }

    fn feature(id: &str, name: &str, at: [f64; 2], props: Value) -> Value {
        let mut p = json!({"id": id, "name": name});
        for (k, v) in props.as_object().unwrap() {
            p[k] = v.clone();
        }
        json!({"type": "Feature", "properties": p, "geometry": {"type": "Point", "coordinates": at}})
    }

    /// The places of a fixture file, read along a line north from (0, -200) to (0, 0), then west.
    fn read(features: Vec<Value>) -> (Vec<Passable>, Vec<[f64; 2]>) {
        let dir = std::env::temp_dir().join(format!("sidewinder-cues-{}-{}", std::process::id(), features.len()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("places-{}.geojson", rand_suffix(&features)));
        std::fs::write(&path, json!({"type": "FeatureCollection", "features": features}).to_string()).unwrap();
        let list = PlaceList::load(&path).unwrap();
        let line = vec![pt(0.0, -200.0), pt(0.0, 0.0), pt(-200.0, 0.0)];
        let ask = AlongAsk {
            corridor: NEAR_M,
            limit: 1000,
            filter: &PlaceFilter::default(),
            exclude: &[],
            only: None,
        };
        let found = list.along(&line, &ask).unwrap().unwrap().found.ok().unwrap();
        (found.places, line)
    }

    fn rand_suffix(v: &[Value]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        json!(v).to_string().hash(&mut h);
        h.finish()
    }

    /// A left turn at (0, 0), ridden in northward, after a step from (0, -200).
    fn corner(corners: Vec<[f64; 2]>) -> Corner {
        Corner {
            step: 1,
            sign: -2,
            plain: "Turn left".into(),
            unnamed: true,
            ordinal: None,
            at: pt(0.0, 0.0),
            heading: std::f64::consts::FRAC_PI_2,
            left: true,
            corners,
        }
    }

    /// The landmark picked at `corner`, by name, with its side and corner.
    fn landmark(c: &Corner, features: Vec<Value>) -> Option<(String, bool, bool)> {
        let (places, _) = read(features);
        let cands: Vec<Cand> = places.iter().filter(|p| good_enough(p)).map(Cand::new).collect();
        pick(c, &cands, None, 200.0, 0.0).map(|p| (cands[p.i].p.name.clone(), p.left, p.before))
    }

    fn shop(id: &str, name: &str, x: f64, y: f64) -> Value {
        feature(id, name, pt(x, y), json!({"category": "convenience", "tags": ["chain"], "quality": 2}))
    }

    #[test]
    fn a_sign_within_25_m() {
        let c = corner(vec![]);
        // A convenience store at the corner, before it on the left.
        assert_eq!(
            landmark(&c, vec![shop("a", "FamilyMart", -10.0, -10.0)]),
            Some(("FamilyMart".into(), true, true))
        );
        // 30 m off: none.
        assert_eq!(landmark(&c, vec![shop("a", "FamilyMart", -10.0, -28.5)]), None);
        // A named place with no sign and no chain: none.
        let cafe = feature("b", "Blue Door", pt(-8.0, -8.0), json!({"category": "cafe", "quality": 6}));
        assert_eq!(landmark(&c, vec![cafe]), None);
        // Any chain does, whatever its kind.
        let chain = feature("b", "Doutor", pt(-8.0, -8.0), json!({"category": "cafe", "tags": ["chain"], "quality": 2}));
        assert_eq!(landmark(&c, vec![chain]), Some(("Doutor".into(), true, true)));
        // A chain of no known kind doesn't.
        let unknown = feature("b", "Axis", pt(-8.0, -8.0), json!({"tags": ["chain"], "quality": 2}));
        assert_eq!(landmark(&c, vec![unknown]), None);
        // Clutter never does, chain or not.
        let atm = feature("b", "Seven Bank", pt(-8.0, -8.0), json!({"category": "atm", "tags": ["chain"], "quality": 2}));
        assert_eq!(landmark(&c, vec![atm]), None);
        // Below the quality floor: none.
        let poor = feature("b", "Lawson", pt(-8.0, -8.0), json!({"category": "convenience", "quality": 1}));
        assert_eq!(landmark(&c, vec![poor]), None);
    }

    #[test]
    fn never_near_a_different_corner() {
        // A corner 50 m on: a shop 10 m past ours is 40 m from it, and fine...
        let ok = corner(vec![pt(0.0, 50.0)]);
        assert_eq!(
            landmark(&ok, vec![shop("a", "FamilyMart", 8.0, 10.0)]),
            Some(("FamilyMart".into(), false, false))
        );
        // ...but one 15 m past ours is 35 m from it: which corner? None.
        assert_eq!(landmark(&ok, vec![shop("a", "FamilyMart", 8.0, 15.0)]), None);
        // The previous step's junction counts too.
        let short = corner(vec![pt(0.0, -45.0)]);
        assert_eq!(landmark(&short, vec![shop("a", "FamilyMart", -8.0, -10.0)]), None);
    }

    #[test]
    fn not_a_sign_passed_earlier_in_the_step() {
        let c = corner(vec![]);
        let here = shop("a", "FamilyMart Dogenzaka", -10.0, -10.0);
        // The same chain 120 m back along the step: the rider would stop there.
        let back = shop("b", "FamilyMart Shibuya", 10.0, -120.0);
        assert_eq!(landmark(&c, vec![here.clone(), back]), None);
        // Another chain back there is fine.
        let other = shop("b", "Lawson", 10.0, -120.0);
        assert_eq!(landmark(&c, vec![here, other]).map(|l| l.0), Some("FamilyMart Dogenzaka".into()));
    }

    #[test]
    fn repeated_sign_still_refuses_landmark_when_read_cap_is_hit() {
        struct Counting {
            inner: PlaceList,
            calls: AtomicUsize,
        }
        impl PlaceSource for Counting {
            fn along(&self, line: &[[f64; 2]], ask: &AlongAsk) -> Result<Option<crate::place_source::Along>, &'static str> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                self.inner.along(line, ask)
            }
            fn outline(&self, near: [f64; 2], id: &str) -> Option<([f64; 2], sidewinder_core::outline::Polygons)> {
                self.inner.outline(near, id)
            }
        }
        // 800 m route: 600 m north step to (0, 0), then 200 m west.
        // At 1 place per 5 m, the route read cap is 160 places (160 five-metre bins).
        let line = [pt(0.0, -600.0), pt(0.0, 0.0), pt(-200.0, 0.0)];
        let run = |features: Vec<Value>| -> (Value, usize) {
            let fc = json!({"type": "FeatureCollection", "features": features});
            let list = PlaceList::parse(&fc.to_string(), "2026-11-19T00:00:00Z").unwrap();
            let source = Counting {
                inner: list,
                calls: AtomicUsize::new(0),
            };
            let mut out = json!({
                "geometry": {"type": "LineString", "coordinates": line.map(|p| [p[0], p[1], 0.0])},
                "steps": [
                    {"from": 0, "to": 1, "text": "Continue"},
                    {"from": 1, "to": 2, "text": "Turn left"},
                ],
                "meta": {},
                "attribution": [],
            });
            landmarks(&source, &mut out, &[corner(vec![])]);
            (out, source.calls.load(Ordering::Relaxed))
        };
        // Fill 159 of the 160 five-metre bins with higher-quality cafes (not landmarks),
        // leaving bin 118 (at in [590, 595), y in [-10, -5)) open for the corner shop so the
        // first read keeps it while dropping the lower-quality shop sharing bin 96 (y = -117.5).
        let mut crowd: Vec<Value> = Vec::new();
        for b in 0..120 {
            if b == 118 {
                continue;
            }
            let y = -600.0 + (b as f64 + 0.5) * 5.0;
            // East side near the junction stays closer to the north leg than to the west leg.
            let x = if y > -20.0 { 10.0 } else { -10.0 };
            crowd.push(feature(
                &format!("c-{b}"),
                &format!("Cafe {b}"),
                pt(x, y),
                json!({"category": "cafe", "quality": 8}),
            ));
        }
        for b in 0..40 {
            let x = -(b as f64 + 0.5) * 5.0;
            crowd.push(feature(
                &format!("w-{b}"),
                &format!("West Cafe {b}"),
                pt(x, 10.0),
                json!({"category": "cafe", "quality": 8}),
            ));
        }
        // Closer to the north leg (7.5 m) than to the west leg (8.5 m), so it lands in bin 118.
        let here = shop("here", "FamilyMart Dogenzaka", -7.5, -8.5);
        // Same-sign shop earlier in the step on the same side, sharing bin 96 with Cafe 96:
        // dropped by the per-5 m route cap, yet must still refuse the corner landmark.
        let mut repeated = crowd.clone();
        repeated.push(here.clone());
        repeated.push(shop("earlier", "FamilyMart Shibuya", -10.0, -117.5));
        let (out, calls) = run(repeated);
        assert_eq!(calls, 2);
        assert!(
            out["steps"][1].get("landmark").is_none(),
            "earlier same-sign shop dropped by cap must refuse landmark: {}",
            out["steps"][1]
        );

        // Another sign in that same crowded bin does not refuse the corner landmark.
        let mut distinct = crowd.clone();
        distinct.push(here);
        distinct.push(shop("earlier", "Lawson", -10.0, -117.5));
        let (out, calls) = run(distinct);
        assert_eq!(calls, 2);
        assert_eq!(out["steps"][1]["landmark"]["name"], json!("FamilyMart Dogenzaka"));

        // A corner shop dropped by the per-5 m route cap is not newly named by the refusal check,
        // and no uncapped read is issued when no corner got a pick.
        let mut dropped_corner = crowd;
        dropped_corner.push(feature("c-118", "Cafe 118", pt(-7.5, -8.5), json!({"category": "cafe", "quality": 8})));
        dropped_corner.push(shop("corner-dropped", "Lawson", -7.5, -8.5));
        let (out, calls) = run(dropped_corner);
        assert_eq!(calls, 1);
        assert!(
            out["steps"][1].get("landmark").is_none(),
            "dropped corner shop must not be newly named: {}",
            out["steps"][1]
        );
    }

    #[test]
    fn uncapped_check_reads_once_across_corners_and_skips_on_error() {
        enum Second {
            Pass,
            Err(&'static str),
            Busy(&'static str),
        }
        struct Spy {
            inner: PlaceList,
            second: Second,
            calls: AtomicUsize,
        }
        impl PlaceSource for Spy {
            fn along(&self, line: &[[f64; 2]], ask: &AlongAsk) -> Result<Option<crate::place_source::Along>, &'static str> {
                let n = self.calls.fetch_add(1, Ordering::Relaxed);
                if n >= 1 {
                    match self.second {
                        Second::Pass => {}
                        Second::Err(code) => return Err(code),
                        Second::Busy(code) => {
                            return Ok(Some(crate::place_source::Along {
                                stamp: json!({"region": "place-list", "builtAt": "2026-11-19T00:00:00Z"}),
                                found: Err(code),
                            }));
                        }
                    }
                }
                self.inner.along(line, ask)
            }
            fn outline(&self, near: [f64; 2], id: &str) -> Option<([f64; 2], sidewinder_core::outline::Polygons)> {
                self.inner.outline(near, id)
            }
        }
        // 1000 m route: 600 m north to (0, 0), left 200 m west to (-200, 0), right 200 m north to (-200, 200).
        let line = [pt(0.0, -600.0), pt(0.0, 0.0), pt(-200.0, 0.0), pt(-200.0, 200.0)];
        let corners = [
            corner(vec![]),
            Corner {
                step: 2,
                sign: 2,
                plain: "Turn right".into(),
                unnamed: true,
                ordinal: None,
                at: pt(-200.0, 0.0),
                heading: std::f64::consts::PI,
                left: false,
                corners: vec![],
            },
        ];
        let run = |features: Vec<Value>, second: Second| -> (Value, Landmarks, usize) {
            let fc = json!({"type": "FeatureCollection", "features": features});
            let list = PlaceList::parse(&fc.to_string(), "2026-11-19T00:00:00Z").unwrap();
            let spy = Spy {
                inner: list,
                second,
                calls: AtomicUsize::new(0),
            };
            let mut out = json!({
                "geometry": {"type": "LineString", "coordinates": line.map(|p| [p[0], p[1], 0.0])},
                "steps": [
                    {"from": 0, "to": 1, "text": "Continue"},
                    {"from": 1, "to": 2, "text": "Turn left"},
                    {"from": 2, "to": 3, "text": "Turn right"},
                ],
                "meta": {},
                "attribution": [],
            });
            let done = landmarks(&spy, &mut out, &corners);
            (out, done, spy.calls.load(Ordering::Relaxed))
        };

        let here1 = shop("here1", "FamilyMart Dogenzaka", -7.5, -8.5);
        let here2 = shop("here2", "Lawson", -191.5, 7.5);
        // Uncapped: 1 read covers both corners.
        let (out, done, calls) = run(vec![here1.clone(), here2.clone()], Second::Pass);
        assert_eq!(calls, 1);
        assert_eq!(done.error, None);
        assert_eq!(out["steps"][1]["landmark"]["name"], json!("FamilyMart Dogenzaka"));
        assert_eq!(out["steps"][2]["landmark"]["name"], json!("Lawson"));

        // Capped (200 bins): fill 198 bins with cafes, leaving bin 118 for here1 and bin 158 for here2,
        // plus an earlier FamilyMart dropped from bin 96.
        let mut features: Vec<Value> = Vec::new();
        for b in 0..120 {
            if b == 118 {
                continue;
            }
            let y = -600.0 + (b as f64 + 0.5) * 5.0;
            let x = if y > -20.0 { 10.0 } else { -10.0 };
            features.push(feature(
                &format!("n-{b}"),
                &format!("North Cafe {b}"),
                pt(x, y),
                json!({"category": "cafe", "quality": 8}),
            ));
        }
        for w in 0..40 {
            if w == 38 {
                continue;
            }
            let x = -(w as f64 + 0.5) * 5.0;
            let y = if x < -180.0 { -10.0 } else { 10.0 };
            features.push(feature(
                &format!("w-{w}"),
                &format!("West Cafe {w}"),
                pt(x, y),
                json!({"category": "cafe", "quality": 8}),
            ));
        }
        for n in 0..40 {
            let y = (n as f64 + 0.5) * 5.0;
            let x = if y < 20.0 { -210.0 } else { -190.0 };
            features.push(feature(
                &format!("e-{n}"),
                &format!("End Cafe {n}"),
                pt(x, y),
                json!({"category": "cafe", "quality": 8}),
            ));
        }
        features.push(here1);
        features.push(here2);
        features.push(shop("earlier", "FamilyMart Shibuya", -10.0, -117.5));

        // Both corners share ONE uncapped read (2 calls total): corner 1 refused, corner 2 named.
        let (out, done, calls) = run(features.clone(), Second::Pass);
        assert_eq!(calls, 2);
        assert_eq!(done.error, None);
        assert!(out["steps"][1].get("landmark").is_none());
        assert_eq!(out["steps"][2]["landmark"]["name"], json!("Lawson"));

        // On error or busy from the uncapped read, set error once, don't retry per corner,
        // and skip corners that needed verification.
        for second in [Second::Err("unavailable"), Second::Busy("busy")] {
            let expected = match second {
                Second::Err(c) | Second::Busy(c) => Some(c),
                Second::Pass => None,
            };
            let (out, done, calls) = run(features.clone(), second);
            assert_eq!(calls, 2);
            assert_eq!(done.error, expected);
            assert!(out["steps"][1].get("landmark").is_none());
            assert!(out["steps"][2].get("landmark").is_none());
        }
    }

    #[test]
    fn a_sign_before_a_chain_and_the_turns_side_first() {
        let c = corner(vec![]);
        // A chain cafe nearer, a bank further: the bank, by its sign.
        let cafe = feature("a", "Doutor", pt(-5.0, -5.0), json!({"category": "cafe", "tags": ["chain"], "quality": 2}));
        let bank = feature("b", "Mizuho", pt(12.0, 12.0), json!({"category": "bank", "quality": 7}));
        assert_eq!(landmark(&c, vec![cafe, bank]), Some(("Mizuho".into(), false, false)));
        // Two signs: the one on the turn's side, before the junction.
        let right = shop("a", "Lawson", 6.0, -6.0);
        let left_after = shop("b", "Ministop", -12.0, 12.0);
        let left_before = shop("c", "FamilyMart", -14.0, -14.0);
        assert_eq!(
            landmark(&c, vec![right.clone(), left_after.clone(), left_before]).map(|l| l.0),
            Some("FamilyMart".into())
        );
        assert_eq!(landmark(&c, vec![right, left_after]).map(|l| l.0), Some("Ministop".into()));
    }

    #[test]
    fn a_turn_inside_a_campus_has_no_landmark() {
        let c = corner(vec![]);
        let campus = json!({"type": "Feature", "properties": {"id": "u", "name": "State University", "category": "university", "quality": 8},
            "geometry": {"type": "Polygon", "coordinates": [[pt(-100.0, -100.0), pt(100.0, -100.0), pt(100.0, 100.0), pt(-100.0, 100.0), pt(-100.0, -100.0)]]}});
        assert_eq!(landmark(&c, vec![campus]), None);
        // Its edge 21 m off the junction is a landmark, measured to the edge.
        let beside = json!({"type": "Feature", "properties": {"id": "u", "name": "State University", "category": "university", "quality": 8},
            "geometry": {"type": "Polygon", "coordinates": [[pt(-215.0, 15.0), pt(-15.0, 15.0), pt(-15.0, 215.0), pt(-215.0, 215.0), pt(-215.0, 15.0)]]}});
        assert_eq!(landmark(&c, vec![beside]).map(|l| l.0), Some("State University".into()));
    }

    #[test]
    fn signs_compared_as_a_rider_reads_them() {
        let (places, _) = read(vec![
            shop("a", "FamilyMart 渋谷店", 0.0, -10.0),
            shop("b", "ファミリーマート 道玄坂店", 0.0, -20.0),
            shop("c", "ファミリーマート 渋谷店", 0.0, -30.0),
            feature("d", "Bank of Tokyo", pt(0.0, -40.0), json!({"category": "bank"})),
            feature("e", "Bank of Kyoto", pt(0.0, -50.0), json!({"category": "bank"})),
        ]);
        let c: Vec<Cand> = places.iter().map(Cand::new).collect();
        let by = |id: &str| c.iter().find(|x| x.p.id == id).unwrap();
        assert!(by("b").same_sign(by("c")), "one chain, two branches");
        assert!(!by("a").same_sign(by("b")), "another script is another sign");
        assert!(!by("d").same_sign(by("e")), "names, not chains, must match");
    }

    #[test]
    fn cues_are_read_strictly() {
        let read = |v: Value| serde_json::from_value::<Vec<Cue>>(v);
        assert_eq!(
            Cues::of(&read(json!(["ordinal"])).unwrap()),
            Cues {
                ordinal: true,
                landmark: false
            }
        );
        assert_eq!(Cues::of(&read(json!(["landmark", "ordinal"])).unwrap()), Cues { ordinal: true, landmark: true });
        assert!(read(json!(["junction"])).is_err());
        assert!(refuse(true, Cues::of(&[Cue::Ordinal])).is_err());
        assert!(refuse(true, Cues::NONE).is_ok() && refuse(false, Cues::of(&[Cue::Landmark])).is_ok());
    }
}
