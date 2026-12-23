//! Equal ground, different OSM representations, through the PBF importer.
//!
//! Known differences remain assertions of the desired equality, ignored with
//! the reason. Run them with `cargo test -p sidewinder-build --release --test
//! integration representation_equivalence:: -- --ignored --nocapture` when fixing a finding.
use sidewinder_osm::test_support as pbf;

use sidewinder_build::{conditional::Date, map_areas, osm::Extract};
use sidewinder_core::{
    cost::{self, Metric, Params},
    crossings::Index,
    graph::{self, Graph},
    instructions::{self, CONTINUE_ON_STREET, FINISH, Instr},
    kinds::{INFRA_NONE, INFRA_PATH, INFRA_PROTECTED},
    route::{self, Route},
    search::{Search, Snap},
};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!("sidewinder-equiv-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn import(path: &Path, scratch: &Path) -> Graph {
    let ex = Extract::read_on(path, scratch, Date::parse("2026-10-18").unwrap()).unwrap();
    sidewinder_build::build(ex, None).unwrap().0
}

fn build(p: &pbf::Pbf) -> Graph {
    let dir = Dir::new();
    let file = pbf::File::new(&p.blocks());
    import(&file.0, &dir.0)
}

fn metric<'g>(g: &'g Graph, model: &str, cached: bool) -> Metric<'g> {
    let p = Params::builtin(model, None).unwrap();
    if cached { Metric::cached(g, p) } else { Metric::lazy(g, p) }
}

fn node(g: &Graph, id: i64) -> u32 {
    g.node_osm.iter().position(|&n| n == id).unwrap() as u32
}

fn arc(g: &Graph, from: i64, to: i64) -> u32 {
    let (from, to) = (node(g, from), node(g, to));
    *g.out_arcs(from).iter().find(|&&a| g.head(a) == to).unwrap()
}

// Bypass only the 200-stretch snapping-island cutoff. Search, route assembly,
// costs, instructions, stored crossing index and API serialization are real.
fn endpoint(g: &Graph, id: i64) -> Snap {
    let v = node(g, id);
    let de = g.out_arcs(v)[0];
    let edge = de >> 1;
    let back = de & 1 == 1;
    Snap {
        edge,
        frac: if back { 1.0 } else { 0.0 },
        point: g.coord(v),
        seg: if back { g.edge_points(edge as usize).len() as u32 - 2 } else { 0 },
        dist_m: 0.0,
        original: None,
        dir: None,
    }
}

fn trip(g: &Graph, m: &Metric, from: i64, to: i64) -> Route {
    let (a, b) = (endpoint(g, from), endpoint(g, to));
    let f = Search::new(g).route(g, m, &a, &b).expect("both representations must route");
    route::assemble(g, m, &f, &a, &b)
}

fn answer(g: &Graph, m: &Metric, r: &Route) -> serde_json::Value {
    sidewinder_server::shape(g, m, std::slice::from_ref(r), &Index::from_graph(g))
}

fn close(a: f64, b: f64, tolerance: f64, what: &str) {
    assert!(
        a.is_finite() && b.is_finite() && (a - b).abs() <= tolerance,
        "{what}: {a} vs {b}, tolerance {tolerance}"
    );
}

fn same_instructions(a: &[Instr], b: &[Instr]) {
    assert_eq!(a.len(), b.len(), "instruction counts: {a:?} vs {b:?}");
    for (a, b) in a.iter().zip(b) {
        assert_eq!((a.sign, &a.name, a.exit, a.ferry, a.text()), (b.sign, &b.name, b.exit, b.ferry, b.text()));
        // Indices can differ when one representation retains an extra midpoint.
        close(a.distance, b.distance, 0.02, "instruction metres");
        close(a.time, b.time, 0.002, "instruction seconds");
    }
}

fn split_street(split: bool) -> Graph {
    let mut p = pbf::Pbf::default();
    for id in 1..=5 {
        let tags: &[(&str, &str)] = if id == 4 {
            &[("highway", "crossing"), ("crossing", "traffic_signals")]
        } else {
            &[]
        };
        p.node(id, -90.004 + id as f64 * 0.001, 38.0, tags);
    }
    p.node(6, -90.0, 37.998, &[]);
    p.node(7, -90.0, 38.002, &[]);
    let tags = [("highway", "residential"), ("name", "Equal Street"), ("surface", "asphalt"), ("maxspeed", "30")];
    if split {
        p.way(10, &[1, 2, 3], &tags);
        p.way(11, &[3, 4, 5], &tags);
    } else {
        p.way(10, &[1, 2, 3, 4, 5], &tags);
    }
    p.way(
        20,
        &[6, 4, 7],
        &[("highway", "primary"), ("name", "Busy Street"), ("maxspeed", "60"), ("lanes", "4")],
    );
    build(&p)
}

#[test]
fn split_way_preserves_access_costs_instructions_and_api_crossings() {
    let (whole, split) = (split_street(false), split_street(true));
    assert_eq!(split.n_edges(), whole.n_edges() + 1, "the untagged midpoint really adds a stretch");
    for model in ["safer", "direct", "explore", "walk-direct", "walk-chill", "walk-explore"] {
        for cached in [false, true] {
            let (a, b) = (metric(&whole, model, cached), metric(&split, model, cached));
            for back in [false, true] {
                let base = arc(&whole, 1, 4) ^ u32::from(back);
                let per_m = a.weight(base) / whole.edge_len((base >> 1) as usize);
                for e in 0..split.n_edges() {
                    if ![10, 11].contains(&split.way_cold(split.edge_way(e)).osm_id()) {
                        continue;
                    }
                    let de = e as u32 * 2 + u32::from(back);
                    assert!(if model.starts_with("walk") {
                        cost::foot_usable(&split, de)
                    } else {
                        cost::bike_usable(&split, de)
                    });
                    assert!(a.usable(base) && b.usable(de));
                    close(f64::from(per_m), f64::from(b.weight(de) / split.edge_len(e)), 1e-6, model);
                }
                let (from, to) = if back { (5, 1) } else { (1, 5) };
                let (ra, rb) = (trip(&whole, &a, from, to), trip(&split, &b, from, to));
                close(ra.distance, rb.distance, 0.02, "split metres");
                close(f64::from(ra.weight), f64::from(rb.weight), 0.002, "split total cost");
                let (ia, ib) = (instructions::instructions(&whole, &a, &ra), instructions::instructions(&split, &b, &rb));
                assert_eq!(ia.iter().map(|i| i.sign).collect::<Vec<_>>(), [CONTINUE_ON_STREET, FINISH]);
                same_instructions(&ia, &ib);
                let (ja, jb) = (answer(&whole, &a, &ra), answer(&split, &b, &rb));
                assert_eq!(ja["crossings"].as_array().unwrap().len(), 1, "nonempty crossing oracle: {ja}");
                assert_eq!(ja["crossings"][0]["light"], true);
                assert_eq!(ja["crossings"], jb["crossings"], "{model}, reverse {back}");
            }
        }
    }
}

fn cycle_track(separate: bool) -> Graph {
    let mut p = pbf::Pbf::default();
    for (id, x, y) in [
        (1, 0.0, 0.0),
        (2, 0.002, 0.0),
        (3, 0.004, 0.0),
        (4, 0.0001, -0.00004),
        (5, 0.0039, -0.00004),
        (6, -0.0002, 0.0),
        (7, 0.0042, 0.0),
    ] {
        p.node(id, -90.0 + x, 38.0 + y, &[]);
    }
    p.way(
        10,
        &[1, 2, 3],
        &[
            ("highway", "primary"),
            ("name", "Track Street"),
            ("surface", "asphalt"),
            ("maxspeed", "60"),
            ("lanes", "4"),
            ("cycleway:left", "no"),
            ("cycleway:right", if separate { "separate" } else { "track" }),
            ("cycleway:right:oneway", "yes"),
        ],
    );
    if separate {
        p.way(
            20,
            &[1, 4, 5, 3],
            &[("highway", "cycleway"), ("surface", "asphalt"), ("oneway", "yes"), ("foot", "no")],
        );
    }
    // Identical approaches remove ambiguity about which parallel way owns
    // an endpoint snap at a shared junction.
    p.way(30, &[6, 1], &[("highway", "residential"), ("surface", "asphalt")]);
    p.way(40, &[3, 7], &[("highway", "residential"), ("surface", "asphalt")]);
    build(&p)
}

#[test]
fn attached_and_separate_track_preserve_direction_and_calm_preference() {
    let (attached, separate) = (cycle_track(false), cycle_track(true));
    let (road, track) = (
        arc(&attached, 1, 3),
        (0..separate.n_edges() as u32 * 2)
            .find(|&a| separate.way_of(a).osm_id == 20 && a & 1 == 0)
            .unwrap(),
    );
    assert!(cost::bike_usable(&attached, road) && cost::bike_usable(&attached, road ^ 1));
    assert!(cost::bike_usable(&separate, track) && !cost::bike_usable(&separate, track ^ 1));
    assert_eq!(attached.way_of(road).infra_for(false), INFRA_PROTECTED);
    assert_eq!(attached.way_of(road).infra_for(true), INFRA_NONE);
    assert_eq!(separate.way_of(track).infra_for(false), INFRA_PATH);
    for w in separate.ways_iter().filter(|w| w.osm_id == 10) {
        assert_eq!((w.infra_for(false), w.infra_for(true)), (INFRA_NONE, INFRA_NONE));
    }
    for cached in [false, true] {
        let (a, b) = (metric(&attached, "safer", cached), metric(&separate, "safer", cached));
        close(
            f64::from(a.weight(road) / attached.edge_len((road >> 1) as usize)),
            f64::from(b.weight(track) / separate.edge_len((track >> 1) as usize)),
            1e-6,
            "track cost per metre",
        );
        let (ra, rb) = (trip(&attached, &a, 6, 7), trip(&separate, &b, 6, 7));
        assert!(
            rb.pieces
                .iter()
                .filter(|p| p.len > 0.01)
                .all(|p| [20, 30, 40].contains(&separate.way_of(p.de).osm_id)),
            "Calm chooses the separate protection"
        );
        // 5% allows the separately drawn track's lateral offset and short
        // end tapers, absent from road-centreline geometry. No intersections
        // or surface differences are introduced, so per-metre price is exact.
        close(f64::from(ra.weight), f64::from(rb.weight), f64::from(ra.weight) * 0.05, "track route cost (5%)");
        if !cached {
            eprintln!(
                "track route: attached {:.4}, separate {:.4} cost units ({:+.3}%), {:.3} vs {:.3} metres",
                ra.weight,
                rb.weight,
                (rb.weight / ra.weight - 1.0) * 100.0,
                ra.distance,
                rb.distance
            );
        }
        assert!(a.weight(road) < a.weight(road ^ 1), "protection beats the unprotected direction");
        let reverse = trip(&separate, &b, 7, 6);
        let reverse_attached = trip(&attached, &a, 7, 6);
        close(f64::from(reverse_attached.weight), f64::from(reverse.weight), 0.002, "unprotected return cost");
        assert!(
            reverse
                .pieces
                .iter()
                .filter(|p| p.len > 0.01)
                .all(|p| [10, 30, 40].contains(&separate.way_of(p.de).osm_id)),
            "return uses the road, not a wrong-way track"
        );
    }
}

fn crossing(on_node: bool) -> Graph {
    let mut p = pbf::Pbf::default();
    for (id, x, y) in [(1, -0.001, 0.0), (2, 0.0, 0.0), (3, 0.001, 0.0), (4, 0.0, -0.002), (5, 0.0, 0.002)] {
        let tags: &[(&str, &str)] = if id != 2 {
            &[]
        } else if on_node {
            &[("highway", "crossing"), ("crossing", "traffic_signals")]
        } else {
            &[("highway", "crossing")]
        };
        p.node(id, -90.0 + x, 38.0 + y, tags);
    }
    let mut tags = vec![
        ("highway", "footway"),
        ("footway", "crossing"),
        ("bicycle", "designated"),
        ("name", "Crosswalk"),
    ];
    if !on_node {
        tags.push(("crossing", "traffic_signals"));
    }
    p.way(10, &[1, 2, 3], &tags);
    p.way(
        20,
        &[4, 2, 5],
        &[("highway", "primary"), ("maxspeed", "60"), ("lanes", "4"), ("name", "Busy Street")],
    );
    build(&p)
}

fn crossing_price(g: &Graph, m: &Metric, back: bool) -> f32 {
    let (a, b) = if back { (arc(g, 3, 2), arc(g, 2, 1)) } else { (arc(g, 1, 2), arc(g, 2, 3)) };
    let single = m.turn(a, b);
    let mut batch = Vec::new();
    m.turns_from(a, &mut batch);
    assert_eq!(
        single,
        batch[g.out_arcs(node(g, 2)).iter().position(|&out| out == b).unwrap()],
        "single/batched crossing price"
    );
    single
}

#[test]
fn crossing_node_and_way_have_equal_walking_price() {
    let (node, way) = (crossing(true), crossing(false));
    for model in ["walk-direct", "walk-chill", "walk-explore"] {
        for cached in [false, true] {
            let (a, b) = (metric(&node, model, cached), metric(&way, model, cached));
            for back in [false, true] {
                assert_eq!(crossing_price(&node, &a, back), a.p.cross_busy_light);
                assert_eq!(crossing_price(&node, &a, back), crossing_price(&way, &b, back));
            }
        }
    }
}

#[test]
fn crossing_node_and_way_preserve_access_distance_and_instructions() {
    let (node, way) = (crossing(true), crossing(false));
    for model in ["safer", "direct", "explore", "walk-direct", "walk-chill", "walk-explore"] {
        for cached in [false, true] {
            let (a, b) = (metric(&node, model, cached), metric(&way, model, cached));
            for (from, to) in [(1, 3), (3, 1)] {
                let (ra, rb) = (trip(&node, &a, from, to), trip(&way, &b, from, to));
                assert!(ra.distance > 150.0, "the route crosses the street");
                close(ra.distance, rb.distance, 0.02, "crossing metres");
                same_instructions(&instructions::instructions(&node, &a, &ra), &instructions::instructions(&way, &b, &rb));
            }
        }
    }
}

#[test]
fn crossing_node_and_way_have_equal_walking_route_cost() {
    let (node, way) = (crossing(true), crossing(false));
    for model in ["walk-direct", "walk-chill", "walk-explore"] {
        for cached in [false, true] {
            let (a, b) = (metric(&node, model, cached), metric(&way, model, cached));
            for (from, to) in [(1, 3), (3, 1)] {
                let (ra, rb) = (trip(&node, &a, from, to), trip(&way, &b, from, to));
                close(
                    f64::from(ra.weight),
                    f64::from(rb.weight),
                    0.002,
                    &format!("{model} walking crossing route cost"),
                );
            }
        }
    }
}

#[test]
fn crossing_node_and_way_have_equal_bike_price() {
    let (node, way) = (crossing(true), crossing(false));
    for model in ["safer", "direct", "explore"] {
        for cached in [false, true] {
            let (a, b) = (metric(&node, model, cached), metric(&way, model, cached));
            for back in [false, true] {
                assert_eq!(crossing_price(&node, &a, back), crossing_price(&way, &b, back), "{model}, reverse {back}");
            }
        }
    }
}

#[test]
fn crossing_node_and_way_have_equal_api_crossings() {
    let (node, way) = (crossing(true), crossing(false));
    for model in ["safer", "walk-chill"] {
        let (a, b) = (metric(&node, model, false), metric(&way, model, false));
        for (from, to) in [(1, 3), (3, 1)] {
            let (ra, rb) = (trip(&node, &a, from, to), trip(&way, &b, from, to));
            let (ja, jb) = (answer(&node, &a, &ra), answer(&way, &b, &rb));
            assert_eq!(ja["crossings"].as_array().unwrap().len(), 1, "crossing oracle: {ja}");
            assert_eq!(ja["crossings"][0]["light"], true);
            assert_eq!(ja["crossings"], jb["crossings"]);
        }
    }
}

// A fifth arm is close enough to fool a shared light grid. Its way signal
// must neither discount nor light the east-west crossing.
fn crossing_arms(incoming: bool, outgoing: bool, unrelated: bool) -> Graph {
    let mut p = pbf::Pbf::default();
    for (id, x, y) in [
        (1, -0.001, 0.0),
        (2, 0.0, 0.0),
        (3, 0.001, 0.0),
        (4, 0.0, -0.002),
        (5, 0.0, 0.002),
        (6, -0.001, 0.001),
    ] {
        let tags: &[(&str, &str)] = if id == 2 { &[("highway", "crossing")] } else { &[] };
        p.node(id, -90.0 + x, 38.0 + y, tags);
    }
    for (id, nodes, signals) in [(10, [1, 2], incoming), (11, [2, 3], outgoing), (12, [6, 2], unrelated)] {
        let mut tags = vec![("highway", "footway"), ("footway", "crossing"), ("bicycle", "designated")];
        if signals {
            tags.push(("crossing", "traffic_signals"));
        }
        p.way(id, &nodes, &tags);
    }
    p.way(
        20,
        &[4, 2, 5],
        &[("highway", "primary"), ("maxspeed", "60"), ("lanes", "4"), ("name", "Busy Street")],
    );
    build(&p)
}

#[test]
fn crossing_signals_belong_to_the_travelled_arms() {
    let plain = crossing_arms(false, false, false);
    let other = crossing_arms(false, false, true);
    let both = crossing_arms(true, true, false);
    for model in ["safer", "direct", "explore", "walk-direct", "walk-chill", "walk-explore"] {
        for cached in [false, true] {
            let (a, b, lit) = (metric(&plain, model, cached), metric(&other, model, cached), metric(&both, model, cached));
            for (g, expected_light) in [(&plain, false), (&other, false), (&both, true)] {
                let m = metric(g, model, cached);
                let r = trip(g, &m, 1, 5);
                let response = answer(g, &m, &r);
                let turns: Vec<_> = response["crossings"].as_array().unwrap().iter().filter(|c| c["kind"] == "left").collect();
                assert_eq!(turns.len(), 1, "one across-traffic turn: {model}");
                assert_eq!(turns[0]["light"], expected_light, "across-traffic signals: {model}");
            }
            // Exercise every turn, including entering/leaving the busy
            // street and the signalled fifth arm, through both readers.
            for g in [&plain, &other, &both] {
                let m = metric(g, model, cached);
                for &out in g.out_arcs(node(g, 2)) {
                    let incoming = out ^ 1;
                    let mut batch = Vec::new();
                    m.turns_from(incoming, &mut batch);
                    for (&outgoing, price) in g.out_arcs(node(g, 2)).iter().zip(batch) {
                        assert_eq!(m.turn(incoming, outgoing), price, "all arms: {model}");
                    }
                }
            }
            for back in [false, true] {
                let (from, to) = if back { (3, 1) } else { (1, 3) };
                assert_eq!(crossing_price(&plain, &a, back), crossing_price(&other, &b, back), "unrelated arm: {model}");
                let (ra, rb) = (trip(&plain, &a, from, to), trip(&other, &b, from, to));
                assert_eq!(ra.weight, rb.weight, "unrelated walking approach: {model}");
                let (ja, jb) = (answer(&plain, &a, &ra), answer(&other, &b, &rb));
                assert_eq!(ja["crossings"].as_array().unwrap().len(), 1);
                assert_eq!(ja["crossings"][0]["light"], false);
                assert_eq!(ja["crossings"], jb["crossings"], "unrelated API arm: {model}");
                for incoming in [false, true] {
                    let own = crossing_arms(incoming, !incoming, true);
                    let m = metric(&own, model, cached);
                    assert_eq!(crossing_price(&own, &m, back), crossing_price(&both, &lit, back), "own arm: {model}");
                    // Only the stretch carrying signals loses the inferred
                    // unmarked penalty; the other approach stays unchanged.
                    for (u, v, signalled) in [(1, 2, incoming), (2, 3, !incoming)] {
                        let de = arc(&own, u, v) ^ u32::from(back);
                        let reference = if signalled { &both } else { &plain };
                        let rm = if signalled { &lit } else { &a };
                        assert_eq!(m.weight(de), rm.weight(arc(reference, u, v) ^ u32::from(back)), "approach: {model}");
                    }
                    let r = trip(&own, &m, from, to);
                    let own_answer = answer(&own, &m, &r);
                    assert_eq!(own_answer["crossings"][0]["light"], true, "own API arm: {model}");
                    assert_eq!(own_answer["coords"], ja["coords"], "signals must not alter API simplification: {model}");
                }
            }
        }
    }
}

#[test]
fn crossing_way_signals_work_with_existing_persisted_node_only_grids() {
    let dir = Dir::new();
    let path = dir.0.join("crossing.swmap");
    let original = crossing(false);
    assert!(original.cross_lights.is_empty(), "way signals never enter the node proximity grid");
    graph::save(&original, &path).unwrap();
    let g = graph::load(&path).unwrap();
    let index = Index::from_graph(&g);
    assert_eq!(index.bytes(), 0, "borrow the existing persisted grids without rebuilding");
    assert_eq!(index.entries()[2], 0);
    for model in ["safer", "walk-chill"] {
        let m = metric(&g, model, false);
        let r = trip(&g, &m, 1, 3);
        let a = sidewinder_server::shape(&g, &m, &[r], &index);
        assert_eq!(a["crossings"][0]["light"], true);
    }
}

fn translated(lon: f64) -> Graph {
    translated_with_traffic(lon, false)
}

fn translated_with_traffic(lon: f64, busy: bool) -> Graph {
    let mut p = pbf::Pbf::default();
    for (id, x, y) in [
        (1, 0.0, 0.0),
        (2, 0.002, 0.0),
        (3, 0.002, 0.002),
        (4, 0.004, 0.002),
        (5, 0.002, -0.002),
        (6, 0.002, 0.004),
    ] {
        p.node(id, (lon + x + 180.0).rem_euclid(360.0) - 180.0, y, &[]);
    }
    for (id, nodes, name) in [
        (10, [1, 2], "First Street"),
        (20, [2, 3], "Second Street"),
        (30, [3, 4], "Third Street"),
        (40, [2, 5], "South Spur"),
        (50, [3, 6], "North Spur"),
    ] {
        p.way(
            id,
            &nodes,
            &[
                ("highway", if busy && [20, 40].contains(&id) { "primary" } else { "residential" }),
                ("name", name),
                ("bicycle", "yes"),
                ("foot", "yes"),
                ("surface", "asphalt"),
                ("maxspeed", if busy && [20, 40].contains(&id) { "60" } else { "30" }),
                ("lanes", if busy && [20, 40].contains(&id) { "4" } else { "2" }),
            ],
        );
    }
    build(&p)
}

fn translation_pair(lon: f64, compare_instructions: bool) {
    let (base, moved) = (translated(0.0), translated(lon));
    for model in ["safer", "direct", "explore", "walk-direct", "walk-chill", "walk-explore"] {
        for cached in [false, true] {
            let (a, b) = (metric(&base, model, cached), metric(&moved, model, cached));
            for from_to in [(1, 2), (2, 3), (3, 4), (2, 5), (3, 6)] {
                for back in [0, 1] {
                    let (da, db) = (arc(&base, from_to.0, from_to.1) ^ back, arc(&moved, from_to.0, from_to.1) ^ back);
                    assert!(a.usable(da) && b.usable(db));
                    assert_eq!(base.de_bearing[da as usize], moved.de_bearing[db as usize], "translated stored bearings");
                    close(
                        f64::from(base.edge_len((da >> 1) as usize)),
                        f64::from(moved.edge_len((db >> 1) as usize)),
                        0.02,
                        "translated stretch metres",
                    );
                    close(f64::from(a.weight(da)), f64::from(b.weight(db)), 0.002, "translated stretch cost");
                }
            }
            for (from, to) in [(1, 4), (4, 1)] {
                let (ra, rb) = (trip(&base, &a, from, to), trip(&moved, &b, from, to));
                // Same latitudes and 1e-7 degree coordinates: only f32 length
                // and weight accumulation may round (2 cm / 0.002 cost units).
                close(ra.distance, rb.distance, 0.02, "translated metres");
                if compare_instructions {
                    let ia = instructions::instructions(&base, &a, &ra);
                    assert!(ia.len() >= 4, "two real corners plus departure/arrival");
                    same_instructions(&ia, &instructions::instructions(&moved, &b, &rb));
                } else {
                    close(f64::from(ra.weight), f64::from(rb.weight), 0.002, "translated total cost");
                    close(ra.time, rb.time, 0.002, "translated seconds");
                }
            }
        }
    }
}

#[test]
fn longitude_translation_preserves_cost_distance_and_instructions() {
    translation_pair(0.5, false);
    translation_pair(0.5, true);
}

#[test]
fn antimeridian_preserves_cost_and_distance() {
    translation_pair(179.999, false);
    translation_pair(179.997, false);
}

fn busy_turn_pair(lon: f64) {
    let (base, moved) = (translated_with_traffic(0.0, true), translated_with_traffic(lon, true));
    for cached in [false, true] {
        let (a, b) = (metric(&base, "safer", cached), metric(&moved, "safer", cached));
        let (incoming, outgoing) = (arc(&base, 1, 2), arc(&base, 2, 3));
        let (mi, mo) = (arc(&moved, 1, 2), arc(&moved, 2, 3));
        assert_eq!(base.way_of(outgoing).level, sidewinder_core::kinds::BUSY);
        let (ra, rb) = (trip(&base, &a, 1, 4), trip(&moved, &b, 1, 4));
        if !cached {
            eprintln!(
                "busy turn at longitude {lon}: {} vs {}, incoming bearing {} vs {}, route cost {} vs {}",
                a.turn(incoming, outgoing),
                b.turn(mi, mo),
                base.bearing_in(incoming),
                moved.bearing_in(mi),
                ra.weight,
                rb.weight
            );
        }
        let mut turns = Vec::new();
        for (g, m, i, o) in [(&base, &a, incoming, outgoing), (&moved, &b, mi, mo)] {
            m.turns_from(i, &mut turns);
            let at = g.out_arcs(g.head(i)).iter().position(|&de| de == o).unwrap();
            assert_eq!(m.turn(i, o), turns[at], "single/batched busy turn");
        }
        close(
            f64::from(a.turn(incoming, outgoing)),
            f64::from(b.turn(mi, mo)),
            0.002,
            "translated left across busy traffic",
        );
        close(f64::from(ra.weight), f64::from(rb.weight), 0.002, "translated busy route cost");
    }
}

#[test]
fn longitude_translation_preserves_busy_turn_price() {
    busy_turn_pair(0.5);
}

#[test]
fn antimeridian_preserves_busy_turn_price() {
    busy_turn_pair(179.999);
}

#[test]
fn antimeridian_preserves_instructions() {
    translation_pair(179.999, true);
    translation_pair(179.997, true);
}

#[test]
fn antimeridian_preserves_walk_area_samples_and_busy_proximity() {
    let dir = Dir::new();
    let path = dir.0.join("empty.geojsonseq");
    std::fs::write(&path, "").unwrap();
    let areas = map_areas::Areas::read(&path).unwrap();
    for lon in [0.0, 179.999, -179.999] {
        let mut p = pbf::Pbf::default();
        for (id, x, y) in [(1, 0.0, 0.0), (2, 0.002, 0.0), (3, 0.0, 0.00005), (4, 0.002, 0.00005)] {
            p.node(id, sidewinder_core::geo::wrap_longitude(lon + x), y, &[]);
        }
        p.way(10, &[1, 2], &[("highway", "primary"), ("maxspeed", "60"), ("lanes", "4")]);
        p.way(20, &[3, 4], &[("highway", "footway")]);
        let g = build(&p);
        let flags = map_areas::flags(&g, &areas);
        assert_eq!(flags, vec![graph::AREA_BUSY; g.n_edges()], "the parallel path is beside busy traffic at {lon}");
    }
}

// A 0.006 degree square with a central 0.002 degree square hole. Cutting
// vertically through the hole makes two simple C-shaped outer polygons
// whose union is exactly the donut, without an inner ring. Each is well
// above the 2,000 m² park cutoff. Probe stretches stay off all boundaries.
type Point = [f64; 2];
fn rings(split: bool) -> Vec<Vec<Point>> {
    let rings = if split {
        vec![
            vec![
                [0., 0.],
                [0.003, 0.],
                [0.003, 0.002],
                [0.002, 0.002],
                [0.002, 0.004],
                [0.003, 0.004],
                [0.003, 0.006],
                [0., 0.006],
                [0., 0.],
            ],
            vec![
                [0.003, 0.],
                [0.006, 0.],
                [0.006, 0.006],
                [0.003, 0.006],
                [0.003, 0.004],
                [0.004, 0.004],
                [0.004, 0.002],
                [0.003, 0.002],
                [0.003, 0.],
            ],
        ]
    } else {
        vec![
            vec![[0., 0.], [0.006, 0.], [0.006, 0.006], [0., 0.006], [0., 0.]],
            vec![[0.002, 0.002], [0.004, 0.002], [0.004, 0.004], [0.002, 0.004], [0.002, 0.002]],
        ]
    };
    rings.into_iter().map(|r| r.into_iter().map(|[x, y]| [-90. + x, 38. + y]).collect()).collect()
}

const PROBES: [(f64, f64, bool); 8] = [
    (0.001, 0.003, true),
    (0.005, 0.003, true),
    (0.003, 0.001, true),
    (0.003, 0.005, true),
    (0.0025, 0.003, false),
    (0.0035, 0.003, false),
    (-0.001, 0.003, false),
    (0.007, 0.003, false),
];

fn park_probes() -> Graph {
    let mut p = pbf::Pbf::default();
    for (i, (x, y, _)) in PROBES.iter().enumerate() {
        p.node(2 * i as i64 + 1, -90. + x, 38. + y - 0.0002, &[]);
        p.node(2 * i as i64 + 2, -90. + x, 38. + y + 0.0002, &[]);
    }
    for i in 0..PROBES.len() as i64 {
        p.way(100 + i, &[2 * i + 1, 2 * i + 2], &[("highway", "footway")]);
    }
    build(&p)
}

fn probe_flags(g: &Graph, areas: &map_areas::Areas) -> Vec<u8> {
    let flags = map_areas::flags(g, areas);
    (0..PROBES.len())
        .map(|i| {
            let edges: Vec<_> = (0..g.n_edges()).filter(|&e| g.way_of(e as u32 * 2).osm_id == 100 + i as i64).collect();
            assert_eq!(edges.len(), 1, "probe imported once");
            let f = flags[edges[0]];
            assert_eq!(f & graph::AREA_PARK != 0, PROBES[i].2, "probe {i}");
            f
        })
        .collect()
}

#[test]
fn park_hole_and_two_outers_have_equal_flags_in_rust() {
    let dir = Dir::new();
    let g = park_probes();
    let mut pairs = Vec::new();
    for split in [false, true] {
        let rings = rings(split);
        let geometries = if split {
            rings.iter().map(|r| serde_json::json!({"type":"Polygon","coordinates":[r]})).collect()
        } else {
            vec![serde_json::json!({"type":"Polygon","coordinates":rings})]
        };
        let text: String = geometries
            .iter()
            .map(|geometry| {
                format!(
                    "{}\n",
                    serde_json::json!({"type":"Feature","geometry":geometry,"properties":{"leisure":"park"}})
                )
            })
            .collect();
        let path = dir.0.join("areas.geojsonseq");
        std::fs::write(&path, text).unwrap();
        let areas = map_areas::Areas::read(&path).unwrap();
        assert_eq!(areas.parks, if split { 2 } else { 1 });
        pairs.push(probe_flags(&g, &areas));
    }
    assert_eq!(pairs[0], pairs[1]);
}

fn park_xml(split: bool) -> String {
    let mut xml = String::from("<osm version=\"0.6\" generator=\"sidewinder-equiv\">\n");
    for (i, (x, y, _)) in PROBES.iter().enumerate() {
        for (id, lat) in [(2 * i + 1, 38. + y - 0.0002), (2 * i + 2, 38. + y + 0.0002)] {
            xml.push_str(&format!("<node id=\"{id}\" lon=\"{}\" lat=\"{lat}\" version=\"1\"/>\n", -90. + x));
        }
    }
    let mut ways = String::new();
    for (i, ring) in rings(split).iter().enumerate() {
        let mut refs = Vec::new();
        for (j, [lon, lat]) in ring[..ring.len() - 1].iter().enumerate() {
            let id = 1000 + i * 100 + j;
            xml.push_str(&format!("<node id=\"{id}\" lon=\"{lon}\" lat=\"{lat}\" version=\"1\"/>\n"));
            refs.push(id);
        }
        refs.push(refs[0]);
        ways.push_str(&format!("<way id=\"{}\" version=\"1\">", 1000 + i));
        for id in refs {
            ways.push_str(&format!("<nd ref=\"{id}\"/>"));
        }
        if split {
            ways.push_str("<tag k=\"leisure\" v=\"park\"/>");
        }
        ways.push_str("</way>\n");
    }
    for i in 0..PROBES.len() {
        xml.push_str(&format!(
            "<way id=\"{}\" version=\"1\"><nd ref=\"{}\"/><nd ref=\"{}\"/><tag k=\"highway\" v=\"footway\"/></way>\n",
            100 + i,
            2 * i + 1,
            2 * i + 2
        ));
    }
    xml.push_str(&ways);
    if !split {
        xml.push_str("<relation id=\"2000\" version=\"1\"><member type=\"way\" ref=\"1000\" role=\"outer\"/><member type=\"way\" ref=\"1001\" role=\"inner\"/><tag k=\"type\" v=\"multipolygon\"/><tag k=\"leisure\" v=\"park\"/></relation>\n");
    }
    xml.push_str("</osm>\n");
    xml
}

#[test]
fn park_hole_and_two_outers_have_equal_flags_through_osmium() {
    match std::process::Command::new("osmium").arg("--version").output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("osmium unavailable: Rust area equivalence still runs; OSM multipolygon assembly was not checked");
            return;
        }
        Err(e) => panic!("cannot run osmium: {e}"),
        Ok(out) => assert!(out.status.success()),
    }
    let mut pairs = Vec::new();
    for split in [false, true] {
        let dir = Dir::new();
        let xml = dir.0.join("park.osm");
        let pbf = dir.0.join("park.osm.pbf");
        std::fs::write(&xml, park_xml(split)).unwrap();
        assert!(
            std::process::Command::new("osmium")
                .arg("cat")
                .arg(&xml)
                .arg("-o")
                .arg(&pbf)
                .status()
                .unwrap()
                .success()
        );
        let g = import(&pbf, &dir.0);
        let areas = map_areas::Areas::from_extract(&pbf, None).unwrap().0;
        assert_eq!(areas.parks, if split { 2 } else { 1 }, "both representations exported");
        pairs.push(probe_flags(&g, &areas));
    }
    assert_eq!(pairs[0], pairs[1]);
}
