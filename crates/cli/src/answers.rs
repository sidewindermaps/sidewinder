//! Routes in the bench's shape, and their explanations: shared by
//! `route-trips` and `score-lines`.
use anyhow::Result;
use serde_json::{Value, json};
use sidewinder_build::tags;
use sidewinder_core::cost;
use sidewinder_core::graph;
use sidewinder_core::instructions;
use sidewinder_core::route;
use sidewinder_core::search::sides;
use sidewinder_server as serve;
use std::path::PathBuf;

/// Opt-in switches for the main walking search and exposure diagnostics.
#[derive(clap::Args)]
pub struct WalkSides {
    /// Enable walking-side modeling for sidewalk presence and mid-block crossings.
    #[arg(long)]
    sides: bool,
    /// Override the map facts with a sidecar (old maps fall back to <graph>.sides).
    #[arg(long)]
    sidewalk_facts: Option<PathBuf>,
    /// Extra edge cost on explicit absent/separate sides; unknown is unchanged.
    #[arg(long = "absent-sidewalk-cost", alias = "absent-factor", default_value_t = 1.0)]
    absent_factor: f32,
}

impl WalkSides {
    pub fn load(&self, g: &graph::Graph, path: &std::path::Path, m: &mut cost::Metric, explain: bool) -> Result<Option<std::sync::Arc<dyn sides::Source>>> {
        if self.sides {
            m.p.sides = true;
        }
        if self.absent_factor != 1.0 {
            m.p.absent_side_factor = self.absent_factor;
        }
        anyhow::ensure!(m.p.sides || m.p.absent_side_factor == 1.0, "absent side factor requires sides");
        anyhow::ensure!(!m.p.sides || m.p.foot, "sides requires a walking model");
        anyhow::ensure!(m.p.absent_side_factor.is_finite() && m.p.absent_side_factor >= 1.0, "invalid absent factor");
        if m.sided() {
            m.tiles = None;
        }
        if self.sidewalk_facts.is_none() {
            if !m.sided() && !(explain && m.p.foot) {
                return Ok(None);
            }
            if !g.way_sides.is_empty() {
                // Diagnostics read the same embedded facts as the main search.
                // Leave side_source unset so routing exercises MapFacts itself.
                return Ok(Some(std::sync::Arc::new(sides::MapFacts)));
            }
            if !m.sided() {
                return Ok(None);
            }
        }
        let default = PathBuf::from(format!("{}.sides", path.display()));
        // Old graphs without a sidecar use unknown sidewalk facts, as the server does.
        if self.sidewalk_facts.is_none() && !default.exists() {
            return Ok(Some(std::sync::Arc::new(sides::MapFacts)));
        }
        let facts = std::sync::Arc::new(sides::Facts::load(g, self.sidewalk_facts.as_deref().unwrap_or(&default))?);
        m.side_source = Some(facts.clone());
        Ok(Some(facts))
    }
}

const LEVELS: [&str; 3] = ["quiet", "moderate", "busy"];

/// Costs on the chosen line, without rerouting it. Area deltas can be negative
/// because parks and vibrant blocks also give bonuses. Turns are paid separately.
pub fn explain_route(g: &graph::Graph, m: &cost::Metric, r: &route::Route) -> Value {
    let mut p = m.p.clone();
    p.park_factor = 1.0;
    p.vibrant_factor = 1.0;
    p.beside_busy_factor = 1.0;
    p.vibrant_busy_factor = 1.0;
    let no_areas = cost::Metric::lazy(g, p);
    // The same private streets open as the route's own view (#92).
    let no_areas = match m.rider_view() {
        Some(view) => no_areas.with_rider_view(view.clone()),
        None => no_areas,
    };
    let mut previous = None;
    let rows: Vec<Value> = r
        .pieces
        .iter()
        .enumerate()
        .map(|(k, piece)| {
            let de = piece.de;
            let e = (de >> 1) as usize;
            let wi = g.way_of(de);
            let share = if g.edge_len[e] > 0.0 { piece.len / f64::from(g.edge_len[e]) } else { 0.0 };
            let turn = previous.map_or(0.0, |before| m.turn(before, de));
            previous = Some(de);
            let mut row = json!({
                "de": de, "way": wi.osm_id, "name": g.name(wi.name), "class": wi.rc().name(),
                "metres": piece.len, "weight": f64::from(m.weight(de)) * share,
                "weight_without_areas": f64::from(no_areas.weight(de)) * share,
                "turn": turn, "area": g.area(e), "foot_priority": wi.foot_priority,
                "foot_access": wi.foot, "foot_network": wi.foot_net, "level": wi.level,
                "from": g.coord(g.tail(de)), "to": g.coord(g.head(de)), "coords": piece.pts,
                "from_flags": g.node_flags[g.tail(de) as usize],
                "to_flags": g.node_flags[g.head(de) as usize],
                "car_arms": if g.car_roads { g.out_arcs(g.tail(de)).iter().filter(|&&a| { let w = g.way_of(a); !w.has(graph::W_BIKE | graph::W_FOOT) && w.has3(graph::W3_CLOSED) }).count() } else { 0 },
            });
            if m.is_car() {
                row["car_speed_kmh"] = json!(sidewinder_core::car::speed(g, de));
                row["maxspeed_kmh"] = json!(wi.maxspeed(de & 1 != 0));
                row["surface"] = json!(g.name(wi.surface));
                row["car_flags"] = json!(sidewinder_core::car::way(g, de).map(|w| w.flags));
                row["from_node"] = json!(g.node_osm[g.tail(de) as usize]);
                row["to_node"] = json!(g.node_osm[g.head(de) as usize]);
                let c = instructions::car_step(g, r, k);
                row["car_sign"] = serde_json::to_value(&c).unwrap();
                row["ref"] = json!(g.name(wi.ref_));
                row["link"] = json!(wi.link != 0);
                row["interval"] = json!([r.piece_first[k], r.piece_first[k] + piece.pts.len() - 1]);
                row["leaving"] = json!(c.leaving);
                row["merge"] = json!(c.merge);
                row["fork"] = json!(instructions::car_fork(g, m, r, k).is_some());
            }
            if !g.car_roads {
                row.as_object_mut().unwrap().remove("car_arms");
            }
            row
        })
        .collect();
    json!(rows)
}

/// Exact sides for experimental routes. Historical centreline matches retain
/// both facts and no asserted side; the ruler reports that ambiguity.
pub fn explain_sides(
    g: &graph::Graph,
    m: &cost::Metric,
    r: &route::Route,
    facts: &dyn sides::Source,
    chosen: Option<&[u8]>,
    factor: f32,
    explain: bool,
) -> Value {
    let mut rows = explain_route(g, m, r);
    for (i, piece) in r.pieces.iter().enumerate() {
        let de = piece.de;
        let row = &mut rows[i];
        if !explain {
            row.as_object_mut().unwrap().remove("car_arms");
        }
        row["sidewalks"] = json!([facts.side(g, de, sides::LEFT), facts.side(g, de, sides::RIGHT)]);
        row["sided"] = json!(sides::sided(g, de));
        if let Some(chosen) = chosen {
            let side = chosen[i];
            row["side"] = json!(side);
            let crossed = if i == 0 {
                Vec::new()
            } else {
                sides::crossed_arms(g, m, r.pieces[i - 1].de, chosen[i - 1], de, side)
            };
            let signals = g.node_flags[g.tail(de) as usize] & sidewinder_core::kinds::N_SIGNALS != 0
                || g.way_of(de).has2(graph::W2_CROSSING_SIGNALS)
                || (i > 0 && g.way_of(r.pieces[i - 1].de).has2(graph::W2_CROSSING_SIGNALS));
            row["corner_crossings"] = json!(
                crossed
                    .iter()
                    .map(|&a| json!({"way":g.way_of(a).osm_id,"level":g.way_of(a).level,"signals":signals}))
                    .collect::<Vec<_>>()
            );
            row["turn"] = json!(if i == 0 {
                0.0
            } else {
                sides::turn(g, m, r.pieces[i - 1].de, chosen[i - 1], de, side)
            });
            if facts.side(g, de, side) == sides::ABSENT {
                row["weight"] = json!(row["weight"].as_f64().unwrap() * f64::from(factor));
                row["weight_without_areas"] = json!(row["weight_without_areas"].as_f64().unwrap() * f64::from(factor));
            }
        }
    }
    rows
}

/// The sights in the map's areas a line passes within SIGHT_REACH_M of
/// (#128), each once: how many, and their detourScores summed.
pub fn sights_passed(g: &graph::Graph, coords: &[[f64; 2]]) -> Value {
    if g.sights.is_empty() || coords.len() < 2 {
        return json!({"count": 0, "score": 0.0});
    }
    let reach = graph::SIGHT_REACH_M;
    let (mut w, mut s, mut e, mut n) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for c in coords {
        (w, s, e, n) = (w.min(c[0]), s.min(c[1]), e.max(c[0]), n.max(c[1]));
    }
    let pad = 0.001;
    let (mut count, mut score) = (0, 0.0);
    for sight in g.sights {
        let p = [sidewinder_core::geo::to_deg(sight.lon), sidewinder_core::geo::to_deg(sight.lat)];
        if p[0] < w - pad || p[0] > e + pad || p[1] < s - pad || p[1] > n + pad {
            continue;
        }
        let (kx, ky) = (111_320.0 * p[1].to_radians().cos(), 110_540.0);
        let near = coords.windows(2).any(|ab| {
            let (ax, ay) = ((ab[0][0] - p[0]) * kx, (ab[0][1] - p[1]) * ky);
            let (bx, by) = ((ab[1][0] - p[0]) * kx, (ab[1][1] - p[1]) * ky);
            let (vx, vy) = (bx - ax, by - ay);
            let l2 = vx * vx + vy * vy;
            let t = if l2 > 0.0 { (-(ax * vx + ay * vy) / l2).clamp(0.0, 1.0) } else { 0.0 };
            (ax + t * vx).hypot(ay + t * vy) <= reach
        });
        if near {
            count += 1;
            score += f64::from(sight.score());
        }
    }
    json!({"count": count, "score": (score * 10.0).round() / 10.0})
}

/// A route in the shape a client's bench reads from GraphHopper. Alleycat
/// uses the API shape so the bench measures its simplified liberty ranges.
pub fn gh_shape(g: &graph::Graph, m: &cost::Metric, r: &route::Route, crossings: &sidewinder_core::crossings::Index) -> Value {
    // Metres in public alleys, for preferAlleys (#31).
    let alley: f64 = r.pieces.iter().filter(|p| g.way_of(p.de).has3(graph::W3_ALLEY)).map(|p| p.len).sum();
    let alley = (alley * 10.0).round() / 10.0;
    // Metres on rough surfaces (unpaved, gravel, cobbles: tags::is_rough).
    let rough: f64 = r.pieces.iter().filter(|p| tags::is_rough(g.name(g.way_of(p.de).surface))).map(|p| p.len).sum();
    let rough = (rough * 10.0).round() / 10.0;
    // Metres on ways with no surface tag at all.
    let untagged: f64 = r.pieces.iter().filter(|p| g.name(g.way_of(p.de).surface).is_empty()).map(|p| p.len).sum();
    let untagged = (untagged * 10.0).round() / 10.0;
    // Metres on signed bike routes and walking routes (profiles.md section 4's `routes`).
    let on = |f: &dyn Fn(&graph::WayInfo) -> bool| -> f64 {
        let m: f64 = r.pieces.iter().filter(|p| f(g.way_of(p.de))).map(|p| p.len).sum();
        (m * 10.0).round() / 10.0
    };
    let signed = json!({"bike": on(&|w| w.bike_net != 0), "walk": on(&|w| w.foot_net != 0)});
    if m.p.alleycat {
        let mut out = serve::shape(g, m, std::slice::from_ref(r), crossings);
        out["weight"] = json!(r.weight);
        out["settled"] = json!(r.settled);
        out["alley"] = json!(alley);
        out["rough"] = json!(rough);
        out["untagged_surface"] = json!(untagged);
        return out;
    }
    let ins = instructions::instructions(g, m, r);
    let rc = route::details(r, |p| g.way_of(p.de).rc().name());
    let names = route::details(r, |p| {
        let n = g.name(g.way_of(p.de).name);
        if n.is_empty() { None } else { Some(n.to_string()) }
    });
    let speeds = route::details(r, |p| g.way_of(p.de).maxspeed(p.de & 1 == 1).map(|s| (s * 100.0).round() as i64));
    let lanes = route::details(r, |p| g.way_of(p.de).lanes);
    let level = route::details(r, |p| g.way_of(p.de).level);
    let infra = route::details(r, |p| g.way_of(p.de).infra_for(p.de & 1 == 1));
    let round = |c: &[f64; 2]| json!([(c[0] * 1e6).round() / 1e6, (c[1] * 1e6).round() / 1e6]);
    // Metres of the route in each of the map areas (none without `sidewinder areas`).
    let area_m = |f: u8| -> f64 {
        let m: f64 = r.pieces.iter().filter(|p| g.area((p.de >> 1) as usize) & f != 0).map(|p| p.len).sum();
        (m * 10.0).round() / 10.0
    };
    // Climbing on stretches that average over 4% uphill: what avoiding hills is about.
    let steep: f64 = r
        .pieces
        .iter()
        .map(|p| {
            let (up, _, slope, _) = g.climb(p.de);
            let el = f64::from(g.edge_len[(p.de >> 1) as usize]);
            if slope > 4.0 && el > 0.0 {
                f64::from(up) * (p.len / el).min(1.0)
            } else {
                0.0
            }
        })
        .sum();
    json!({
        "distance": (r.distance * 1000.0).round() / 1000.0,
        "time": (r.time * 1000.0).round(),
        "weight": r.weight,
        "ascend": (r.ascent * 10.0).round() / 10.0,
        "steep": (steep * 10.0).round() / 10.0,
        "alley": alley,
        "rough": rough,
        "untagged_surface": untagged,
        "signed": signed,
        "areas": {
            "busy": area_m(graph::AREA_BUSY),
            "park": area_m(graph::AREA_PARK),
            // Vibrant as the model counts it (Explore's own, #128).
            "vibrant": area_m(cost::vibrant_flag(g, &m.p)),
            "sight": area_m(graph::AREA_SIGHT),
        },
        "sights": sights_passed(g, &r.coords),
        "descend": (r.descent * 10.0).round() / 10.0,
        "instructions": ins.iter().map(|i| { let mut value = json!({
            "sign": i.sign, "distance": (i.distance * 1000.0).round() / 1000.0, "time": (i.time * 1000.0).round(),
            "street_name": i.name, "text": i.text(), "interval": [i.from, i.to],
        });
            if let Some(car) = &i.car {
                value.as_object_mut().unwrap().extend(serde_json::to_value(car).unwrap().as_object().unwrap().clone());
            }
            value
        }).collect::<Vec<_>>(),
        "coords": r.coords.iter().map(round).collect::<Vec<_>>(),
        "details": {
            "road_class": rc.iter().map(|(a, b, v)| json!([a, b, v])).collect::<Vec<_>>(),
            "street_name": names.iter().map(|(a, b, v)| json!([a, b, v])).collect::<Vec<_>>(),
            "max_speed": speeds.iter().map(|(a, b, v)| json!([a, b, v.map(|s| s as f64 / 100.0)])).collect::<Vec<_>>(),
            "lanes": lanes.iter().map(|(a, b, v)| json!([a, b, if *v == 0 { Value::Null } else { json!(v) }])).collect::<Vec<_>>(),
            "traffic": level.iter().map(|(a, b, v)| { let lv = LEVELS[*v as usize]; json!([a, b, lv]) }).collect::<Vec<_>>(),
            "bike_infra": infra.iter().map(|(a, b, v)| json!([a, b, tags::INFRA_NAMES[*v as usize]])).collect::<Vec<_>>(),
        },
        "settled": r.settled,
    })
}
