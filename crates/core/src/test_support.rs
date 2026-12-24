//! Small explicit street networks and a deliberately slow reference search.
//! The oracle shares edge/turn prices, but none of Search's heap, heuristic,
//! predecessor state, turn batching, or partial-edge search code.
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{self, Graph, WayInfo};
use sidewinder_core::kinds::{Climb, QUIET, RoadClass};
use sidewinder_core::search::{Found, Snap};

fn keep<T>(v: Vec<T>) -> &'static [T] {
    // Graph models memory-mapped storage with static slices. These tiny test
    // fixtures live for the test process, just like the production mappings.
    Box::leak(v.into_boxed_slice())
}

pub fn street() -> WayInfo {
    WayInfo {
        flags: graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD,
        foot: graph::FOOT_FWD | graph::FOOT_BWD,
        bike_priority: 1.0,
        bike_speed_fwd: 18.0,
        bike_speed_bwd: 18.0,
        foot_priority: 10,
        road_class: RoadClass::Residential as u8,
        max_width: graph::NO_WIDTH,
        maxspeed_fwd: 30.0,
        maxspeed_bwd: 30.0,
        level: QUIET,
        ..WayInfo::default()
    }
}

pub fn plain() -> Params {
    Params {
        rules: "plain".into(),
        distance_influence: 0.0,
        ..Params::default()
    }
}

pub struct Street {
    pub from: u32,
    pub to: u32,
    pub way: WayInfo,
    pub shape: Vec<[i32; 2]>,
    pub area: u8,
    pub climb: Climb,
    pub riding_speed: Option<(f32, f32)>,
}

pub struct Network {
    pub nodes: Vec<[i32; 2]>,
    pub flags: Vec<u16>,
    pub streets: Vec<Street>,
}

impl Network {
    pub fn new(nodes: &[[i32; 2]]) -> Self {
        Self {
            nodes: nodes.to_vec(),
            flags: vec![0; nodes.len()],
            streets: Vec::new(),
        }
    }

    pub fn edge(&mut self, from: u32, to: u32) -> &mut Street {
        self.streets.push(Street {
            from,
            to,
            way: street(),
            shape: vec![self.nodes[from as usize], self.nodes[to as usize]],
            area: 0,
            climb: Climb::default(),
            riding_speed: None,
        });
        self.streets.last_mut().unwrap()
    }

    pub fn build(self) -> Graph {
        let mut offsets = vec![0];
        let mut geom = Vec::new();
        let mut length = Vec::new();
        let mut bearings = Vec::new();
        for s in &self.streets {
            assert_eq!(s.shape.first().unwrap(), &self.nodes[s.from as usize]);
            assert_eq!(s.shape.last().unwrap(), &self.nodes[s.to as usize]);
            let points: Vec<_> = s.shape.iter().map(|&p| degrees(p)).collect();
            length.push(points.windows(2).map(|p| graph::haversine(p[0], p[1])).sum::<f64>() as f32);
            let angle = |a, b| (graph::bearing(a, b).rem_euclid(360.0) * 100.0).round() as u16;
            let n = points.len();
            bearings.push([angle(points[0], points[1]), angle(points[n - 2], points[n - 1])]);
            bearings.push([angle(points[n - 1], points[n - 2]), angle(points[1], points[0])]);
            geom.extend_from_slice(&s.shape);
            offsets.push(geom.len() as u32);
        }
        let mut arcs = Vec::new();
        let mut first_out = vec![0];
        for v in 0..self.nodes.len() as u32 {
            for (e, s) in self.streets.iter().enumerate() {
                if s.from == v {
                    arcs.push(e as u32 * 2);
                }
                if s.to == v {
                    arcs.push(e as u32 * 2 + 1);
                }
            }
            first_out.push(arcs.len() as u32);
        }
        let mut ways: Vec<WayInfo> = Vec::with_capacity(self.streets.len());
        let mut ferries: Vec<graph::FerryInfo> = Vec::new();
        for (i, s) in self.streets.iter().enumerate() {
            let mut w = s.way;
            if w.has(graph::W_FERRY) {
                let length_m = if w.bike_speed_bwd < 0.0 { -w.bike_speed_bwd } else { 0.0 };
                ferries.push(graph::FerryInfo {
                    way: i as u32,
                    duration_s: w.bike_speed_fwd,
                    length_m,
                    flags: 0,
                });
                w.bike_speed_fwd = 0.0;
                w.bike_speed_bwd = 0.0;
            }
            ways.push(w);
        }
        let has_explore_vibrant = self.streets.iter().any(|s| s.area & graph::AREA_VIBRANT_EXPLORE != 0);
        let edge_area: Vec<u8> = self
            .streets
            .iter()
            .map(|s| {
                if !has_explore_vibrant && s.area & graph::AREA_VIBRANT != 0 {
                    s.area | graph::AREA_VIBRANT_EXPLORE
                } else {
                    s.area
                }
            })
            .collect();
        let way_flags = keep(vec![0u32; ways.len()]);
        let mut g = Graph::empty();
        g.car_roads = true;
        g.node_osm = keep((0..self.nodes.len() as i64).collect());
        g.node_coord = keep(self.nodes);
        g.node_flags = keep(self.flags.into_iter().map(u32::from).collect());
        g.set_v4_edges(
            keep(self.streets.iter().map(|s| s.from).collect()),
            keep(self.streets.iter().map(|s| s.to).collect()),
            keep((0..self.streets.len() as u32).collect()),
            keep(length),
            keep(self.streets.iter().map(|s| s.climb).collect()),
        );
        g.edge_geom = keep(offsets);
        g.geom_ele = keep(vec![100; geom.len()]);
        g.geom = keep(geom);
        g.first_out = keep(first_out);
        g.arc_de = keep(arcs);
        g.de_bearing = keep(bearings);
        g.set_v4_ways(keep(ways));
        g.way_flags = way_flags;
        g.ferries = keep(ferries);
        g.edge_area = keep(edge_area);
        g.str_offsets = &[0, 0];
        g.meta = b"{}";
        g.riding_speeds = keep(
            self.streets
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.riding_speed.map(|(fwd, bwd)| graph::RidingSpeed { way: i as u32, fwd, bwd }))
                .collect(),
        );
        g.graph_id = graph::compute_graph_id(&g);
        g
    }
}

pub fn degrees(p: [i32; 2]) -> [f64; 2] {
    [graph::to_deg(p[0]), graph::to_deg(p[1])]
}

/// A known point partway along a fixture, independent of the snapping index.
pub fn at(g: &Graph, edge: u32, fraction: f64) -> Snap {
    let points: Vec<_> = g.edge_points(edge as usize).iter().map(|&p| degrees(p)).collect();
    let lengths: Vec<_> = points.windows(2).map(|p| graph::haversine(p[0], p[1])).collect();
    let total: f64 = lengths.iter().sum();
    let mut rest = total * fraction;
    for (i, &len) in lengths.iter().enumerate() {
        if rest <= len || i == lengths.len() - 1 {
            let f = if len > 0.0 { (rest / len).clamp(0.0, 1.0) } else { 0.0 };
            let a = points[i];
            let b = points[i + 1];
            return Snap {
                edge,
                frac: fraction,
                seg: i as u32,
                dist_m: 0.0,
                original: None,
                dir: None,
                point: [a[0] + f * (b[0] - a[0]), a[1] + f * (b[1] - a[1])],
            };
        }
        rest -= len;
    }
    unreachable!()
}

/// Bellman-Ford on an explicit directed graph with virtual start and finish.
/// Each ordinary vertex means arriving at the end of one street direction.
/// Prices come from Metric; all pathfinding and endpoint arcs are built here.
/// A model with sides off. `reference` and `dijkstra` are direction-only,
/// so tests comparing against them pin walking models unsided; sided
/// searches have their own oracle (search/sides.rs).
pub fn unsided(mut p: Params) -> Params {
    p.sides = false;
    p
}

pub fn reference(g: &Graph, m: &Metric, src: &Snap, dst: &Snap) -> Option<f64> {
    let n = g.n_edges() * 2;
    let (start, finish) = (n, n + 1);
    let mut arcs = Vec::new();
    let mut arc = |a: usize, b: usize, cost: f64| {
        if cost.is_finite() {
            arcs.push((a, b, cost));
        }
    };
    for de in 0..n as u32 {
        let weight = m.weight(de) as f64;
        if de / 2 == src.edge {
            let share = if de % 2 == 0 { 1.0 - src.frac } else { src.frac };
            arc(start, de as usize, weight * share);
        }
        if src.edge == dst.edge && de / 2 == src.edge {
            let share = if de % 2 == 0 { dst.frac - src.frac } else { src.frac - dst.frac };
            if share >= 0.0 {
                arc(start, finish, weight * share);
            }
        }
        for next in 0..n as u32 {
            if g.head(de) != g.tail(next) {
                continue;
            }
            let turn = m.turn(de, next) as f64;
            let cost = m.weight(next) as f64;
            arc(de as usize, next as usize, turn + cost);
            if next / 2 == dst.edge {
                let share = if next % 2 == 0 { dst.frac } else { 1.0 - dst.frac };
                arc(de as usize, finish, turn + cost * share);
            }
        }
    }
    let mut distance = vec![f64::INFINITY; n + 2];
    distance[start] = 0.0;
    for _ in 0..n + 1 {
        let mut changed = false;
        for &(a, b, w) in &arcs {
            let d = distance[a] + w;
            if d < distance[b] {
                distance[b] = d;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    distance[finish].is_finite().then_some(distance[finish])
}

pub fn close(actual: f64, expected: f64, context: &str) {
    let tolerance = 0.001 + expected.abs() * 1e-5;
    assert!(
        (actual - expected).abs() <= tolerance,
        "{context}: {actual} != {expected} (tolerance {tolerance})"
    );
}

pub fn validate(g: &Graph, m: &Metric, src: &Snap, dst: &Snap, found: &Found) {
    assert_eq!(found.des[0] / 2, src.edge);
    assert_eq!(found.des.last().unwrap() / 2, dst.edge);
    let mut weight = 0.0;
    for (i, &de) in found.des.iter().enumerate() {
        assert!(m.usable(de));
        let share = if found.des.len() == 1 {
            if de % 2 == 0 { dst.frac - src.frac } else { src.frac - dst.frac }
        } else if i == 0 {
            if de % 2 == 0 { 1.0 - src.frac } else { src.frac }
        } else if i == found.des.len() - 1 {
            if de % 2 == 0 { dst.frac } else { 1.0 - dst.frac }
        } else {
            1.0
        };
        assert!(share >= 0.0, "a partial street was travelled against its direction");
        weight += m.weight(de) as f64 * share;
        if i > 0 {
            let before = found.des[i - 1];
            assert_eq!(g.head(before), g.tail(de), "disconnected route");
            weight += m.turn(before, de) as f64;
        }
    }
    close(found.weight as f64, weight, "path cost");
    let route = sidewinder_core::route::assemble(g, m, found, src, dst);
    assert!(graph::haversine(route.coords[0], src.point) < 0.001);
    assert!(graph::haversine(*route.coords.last().unwrap(), dst.point) < 0.001);
    assert_eq!(route.coords.len(), route.ele.len());
    assert!(route.time.is_finite() && route.time >= 0.0);
    let length: f64 = route.coords.windows(2).map(|p| graph::haversine(p[0], p[1])).sum();
    close(route.distance, length, "geometry length");
    for pair in route.pieces.windows(2) {
        assert!(graph::haversine(*pair[0].pts.last().unwrap(), pair[1].pts[0]) < 0.001);
    }
}

fn point(x: f64, y: f64) -> [i32; 2] {
    [
        (-90.0e7 + x / (38_f64.to_radians().cos() * 111320.0) * 1e7).round() as i32,
        (38.0e7 + y / 110540.0 * 1e7).round() as i32,
    ]
}

/// A kilometre of busy primary between two quiet ends, and a quiet way
/// round it `round` metres out each side.
pub fn shortcut_network(round: f64) -> Network {
    let mut n = Network::new(&[
        point(-100.0, 0.0),
        point(0.0, 0.0),
        point(1000.0, 0.0),
        point(1100.0, 0.0),
        point(0.0, round),
        point(1000.0, round),
    ]);
    n.edge(0, 1);
    let busy = n.edge(1, 2);
    busy.way.road_class = RoadClass::Primary as u8;
    busy.way.level = sidewinder_core::kinds::BUSY;
    busy.way.maxspeed_fwd = 60.0;
    busy.way.maxspeed_bwd = 60.0;
    n.edge(2, 3);
    for (a, b) in [(1, 4), (4, 5), (5, 2)] {
        n.edge(a, b);
    }
    n
}

/// Builds and attaches a validated in-memory `SWCHAR01` street-character sidecar
/// to `g` for unit and integration tests.
pub fn attach_character(g: &mut Graph, channel_names: &[&str], entries: &[(u32, &[u8])]) {
    attach_character_with_tod(g, channel_names, entries, &[]);
}

/// Builds and attaches a validated in-memory `SWCHAR01` street-character sidecar
/// with optional per-edge `tod_periods` (`[morning, day, evening, late]` nibbles)
/// to `g` for unit and integration tests.
pub fn attach_character_with_tod(g: &mut Graph, channel_names: &[&str], entries: &[(u32, &[u8])], tod_entries: &[(u32, [u8; 4])]) {
    let channels: Vec<graph::ChannelMeta> = channel_names.iter().map(|&id| graph::ChannelMeta::named(id)).collect();
    let builtin_slots = graph::validate_channels(&channels).expect("valid test channels");
    let (active_bits, rank_dir, values) = graph::pack_sparse_nibbles(g.n_edges(), channels.len(), entries).expect("pack sparse nibbles");
    let tod_periods = if tod_entries.is_empty() {
        Vec::new()
    } else {
        graph::pack_tod_periods(g.n_edges(), &active_bits, tod_entries).expect("pack tod periods")
    };
    let channels_json = serde_json::to_vec(&channels).expect("channels json");
    let char_id = graph::compute_char_id_with_tod(&channels_json, &active_bits, &values, &tod_periods);
    let n_active = *rank_dir.last().unwrap_or(&0) as usize;
    let stride = channels.len().div_ceil(2);
    let meta = serde_json::to_vec(&serde_json::json!({
        "format": graph::CHAR_FORMAT,
        "char_id": sidewinder_core::sha256::hex(&char_id),
        "n_edges": g.n_edges(),
        "n_active": n_active,
        "n_channels": channels.len(),
    }))
    .expect("meta json");
    g.character = Some(graph::CharacterData {
        char_id,
        channels: channels.into(),
        builtin_slots,
        stride,
        n_active,
        active_bits: keep(active_bits),
        rank_dir: keep(rank_dir),
        values: keep(values),
        tod_periods: if tod_periods.is_empty() { &[] } else { keep(tod_periods) },
        meta: keep(meta),
    });
}
