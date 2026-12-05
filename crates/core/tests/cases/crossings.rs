use crate::support::Network;
use serde_json::{Value, json};
use sidewinder_core::crossings::{self, Index, data};
use sidewinder_core::graph::{self, Graph};
use sidewinder_core::kinds::{BUSY, MODERATE, N_SIGNALS, QUIET, RoadClass};
use std::io::Write;
use std::process::{Command, Stdio};

fn network(origin: [f64; 2], kind: usize) -> Graph {
    let point = |x: f64, y: f64| {
        [
            ((origin[0] + x / (origin[1].to_radians().cos() * 111320.0)) * 1e7).round() as i32,
            ((origin[1] + y / 110540.0) * 1e7).round() as i32,
        ]
    };
    let mut n = Network::new(&[
        point(0.0, -150.0),
        point(0.0, 150.0),
        point(10.0, -150.0),
        point(10.0, 150.0),
        point(-150.0, 0.0),
        point(150.0, 0.0),
        point(10.0, if kind == 2 { 26.0 } else { 20.0 }),
    ]);
    let w = &mut n.edge(0, 1).way;
    w.name = 1;
    w.road_class = RoadClass::Primary as u8;
    w.level = BUSY;
    match kind {
        3 => w.level = MODERATE,
        4 => w.flags |= graph::W_BRIDGE,
        5 => w.flags |= graph::W_TUNNEL,
        6 => w.flags2 |= graph::W2_AREA,
        7 => w.road_class = RoadClass::Residential as u8,
        8 => w.level = QUIET,
        _ => (),
    }
    if matches!(kind, 1 | 2 | 10) {
        n.flags[6] = N_SIGNALS;
    }
    if kind == 9 {
        n.edge(4, 5).way.flags |= graph::W_BRIDGE;
    }
    if kind >= 10 {
        let w = &mut n.edge(3, 2).way;
        // Both sides of a divided street run in opposite directions.
        w.name = if kind == 11 { 2 } else { 1 };
        w.road_class = RoadClass::Primary as u8;
        w.level = MODERATE;
    }
    if kind == 12 {
        // A repeated point gives a zero-length piece; both stretches have the
        // same OSM ID, as a way split at a junction does.
        n.streets[0].shape.insert(1, point(0.0, 0.0));
        n.streets[0].shape.insert(1, point(0.0, 0.0));
    }
    if kind == 13 {
        n.streets[0].way.name = 0;
        n.streets[1].way.name = 0;
    }
    if kind == 14 {
        n.streets[0].way.name = 0;
        n.streets[0].way.ref_ = 1;
    }
    let mut g = n.build();
    g.str_offsets = &[0, 0, 4, 9];
    g.str_bytes = b"MainOther";
    g
}

#[test]
fn python_parity_for_bridges_lights_clearance_groups_and_cell_boundaries() {
    // The oracle, crossings-oracle.py, is outside engine/ (#113, R2): skipped in a checkout without it.
    let oracle = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../crossings-oracle.py");
    if !oracle.exists() {
        eprintln!("crossings parity skipped: no crossings-oracle.py");
        return;
    }
    let mut inputs = Vec::new();
    let mut actual = Vec::new();
    for origin in [[0.0_f64, 0.0], [-90.0, 38.0], [30.0, -38.0], [179.0, 65.0]] {
        let point = |x: f64, y: f64| [origin[0] + x / (origin[1].to_radians().cos() * 111320.0), origin[1] + y / 110540.0].map(|v| (v * 1e5).round() / 1e5);
        for kind in 0..15 {
            let g = network(origin, kind);
            let index = Index::new(&g);
            let path = std::env::temp_dir().join(format!("sidewinder-crossings-{}.byway", std::process::id()));
            graph::save(&g, &path).unwrap();
            let mapped = graph::load(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            let saved = Index::from_graph(&mapped);
            assert_eq!(saved.bytes(), 0);
            assert_eq!(saved.lists(), index.lists());
            // Grids built under other rules (or unversioned) are scanned, not trusted.
            for other in [json!({"crossing_grids": crossings::GRIDS + 1}), json!({})] {
                let meta: &'static [u8] = serde_json::to_vec(&other).unwrap().leak();
                let stale = Graph { meta, ..mapped.clone() };
                let rescanned = Index::from_graph(&stale);
                // Scanned grids are owned: heap bytes whenever there's anything in them.
                assert_eq!(rescanned.bytes() == 0, index.entries().iter().sum::<usize>() == 0);
                assert_eq!(rescanned.lists(), index.lists());
            }
            // Construction must not inspect edge facts, even for three empty grids.
            let no_facts = Graph {
                edge_way: &[],
                ..mapped.clone()
            };
            assert_eq!(Index::from_graph(&no_facts).entries(), index.entries());
            let straight = vec![point(-100.0, 0.0), point(100.0, 0.0)];
            let cross = index.crossings(&g, &straight);
            let expected_count = usize::from(!matches!(kind, 3..=9));
            assert_eq!(cross.len(), expected_count, "origin {origin:?}, kind {kind}");
            if let Some(c) = cross.first() {
                assert_eq!(c.light, matches!(kind, 1 | 10), "kind {kind}");
            }
            let mut lines = vec![
                straight,
                vec![point(100.0, 0.0), point(-100.0, 0.0)],
                vec![point(-80.0, 0.0), point(0.0, 0.0), point(0.0, 80.0)],   // turn onto
                vec![point(0.0, -80.0), point(0.0, 0.0), point(80.0, 0.0)],   // turn off
                vec![point(-80.0, 0.0), point(10.0, 0.0), point(-80.0, 0.0)], // same side
                vec![point(-80.0, 0.0), point(80.0, 0.0), point(-80.0, 0.0)], // separate visits
                vec![point(-10.0, 0.0), point(10.0, 0.0)],                    // too near at each end
            ];
            for metres in [3.9, 4.1, 11.9, 12.1, 24.9, 25.1, 39.9, 40.1, 59.9, 60.1] {
                lines.push(vec![point(-100.0, metres), point(100.0, metres)]);
            }
            for angle in [0_f64, 24.9, 25.0, 25.1, 45.0, 90.0] {
                let (dx, dy) = (100.0 * angle.to_radians().sin(), 100.0 * angle.to_radians().cos());
                lines.push(vec![point(-dx, -dy), point(dx, dy)]);
            }
            let tile = data(&g, [-180.0, -90.0, 180.0, 90.0]);
            for line in lines {
                let crossings = index.crossings(&g, &line);
                assert_eq!(crossings, saved.crossings(&mapped, &line));
                actual.push(json!(crossings));
                // Repeated tiles must not change ownership or candidate order.
                inputs.push(json!({"coords": line, "tiles": [&tile, &tile]}));
            }
        }
    }
    let mut python = Command::new("python3")
        .args([
            "-I",
            "-c",
            "import json,runpy,sys; c=runpy.run_path(sys.argv[1])['crossings']; print(json.dumps([c(r['coords'],r['tiles']) for r in json.load(sys.stdin)]))",
        ])
        .arg(&oracle)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Read stdout while Python consumes the larger fixture input.
    let mut stdin = python.stdin.take().unwrap();
    let input = serde_json::to_vec(&inputs).unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(&input).unwrap());
    let output = python.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let expected: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    for (i, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
        assert_eq!(actual, expected, "fixture {i}: {}", inputs[i]);
    }
    assert_eq!(actual.len(), expected.len());
}

#[test]
fn a_car_only_viaduct_does_not_hide_a_street_level_crossing() {
    let mut g = network([0.0, 0.0], 9);
    let mut ways = g.ways.to_vec();
    let bridge = ways.iter_mut().find(|w| w.has(graph::W_BRIDGE)).unwrap();
    bridge.flags = graph::W_BRIDGE;
    bridge.flags3 = graph::W3_CLOSED;
    g.ways = Box::leak(ways.into_boxed_slice());
    let line = [[-0.001, 0.0], [0.001, 0.0]];
    g.car_roads = false;
    let old = Index::new(&g);
    assert!(old.crossings(&g, &line).is_empty());
    // A marked experimental map with the old stored selection must rescan.
    g.cross_streets = Box::leak(old.lists()[0].to_vec().into_boxed_slice());
    g.cross_bridges = Box::leak(old.lists()[1].to_vec().into_boxed_slice());
    g.cross_lights = Box::leak(old.lists()[2].to_vec().into_boxed_slice());
    g.meta = br#"{"crossing_grids":2,"car_roads":true}"#;
    g.car_roads = true;
    assert_eq!(Index::from_graph(&g).crossings(&g, &line).len(), 1);
    assert_eq!(Index::new(&g).crossings(&g, &line).len(), 1);
    assert_eq!(data(&g, [-1.0, -1.0, 1.0, 1.0])["bridges"].as_array().unwrap().len(), 0);
    // Alleycat's private bridges still suppress crossings.
    let mut ways = g.ways.to_vec();
    ways.iter_mut().find(|w| w.has(graph::W_BRIDGE)).unwrap().flags3 = graph::W3_PRIVATE;
    g.ways = Box::leak(ways.into_boxed_slice());
    assert!(Index::new(&g).crossings(&g, &line).is_empty());
}

#[test]
fn ramp_crossings_do_not_borrow_lights_from_other_ways() {
    let mut g = network([0.0, 0.0], 10);
    let mut ways = g.ways.to_vec();
    for w in &mut ways {
        w.road_class = RoadClass::Motorway as u8;
        w.link = 1;
        w.level = BUSY;
    }
    g.ways = ways.leak();
    let mut points = g.node_coord.to_vec();
    points[6] = [898, 2171]; // 10 m along, 24 m away: close only to the second hit.
    g.node_coord = points.leak();
    let index = Index::new(&g);
    let found = index.ramp_crossings(&g, &[[-0.001, 0.0], [0.001, 0.0]], &[]);
    assert_eq!(found.len(), 2);
    assert!(!found[0].light);
    assert!(found[1].light);
}

/// The crossed street's class, lanes and speed (a client 150).
fn with_ways(mut g: Graph, edit: impl Fn(usize, &mut graph::WayInfo)) -> Graph {
    let mut ways = g.ways.to_vec();
    for (i, w) in ways.iter_mut().enumerate() {
        edit(i, w);
    }
    g.ways = Box::leak(ways.into_boxed_slice());
    g
}

const LINE: [[f64; 2]; 2] = [[-0.001, 0.0], [0.001, 0.0]];

fn facts(g: &Graph) -> crossings::Facts {
    let found = Index::new(g).crossings(g, &LINE);
    assert_eq!(found.len(), 1);
    found[0].facts
}

#[test]
fn a_crossing_carries_the_crossed_streets_class_lanes_and_speed() {
    // A tagged primary: its lanes and posted speed (the higher direction).
    let g = with_ways(network([0.0, 0.0], 0), |_, w| {
        w.lanes = 4;
        w.maxspeed_fwd = 56.0;
        w.maxspeed_bwd = 50.0;
    });
    assert_eq!(
        facts(&g),
        crossings::Facts {
            class: "primary",
            lanes: Some(4),
            maxspeed: Some(56.0)
        }
    );
    // Untagged: no lanes, no speed. A link keeps its suffix.
    let g = with_ways(network([0.0, 0.0], 0), |_, w| {
        w.lanes = 0;
        w.maxspeed_fwd = f32::NAN;
        w.maxspeed_bwd = f32::NAN;
        w.road_class = RoadClass::Secondary as u8;
    });
    assert_eq!(
        facts(&g),
        crossings::Facts {
            class: "secondary",
            lanes: None,
            maxspeed: None
        }
    );
    assert_eq!(crossings::way_facts(&with_ways(g, |_, w| w.link = 1), 0).class, "secondary_link");
}

#[test]
fn lanes_count_both_ways_as_a_clients_traffic_rule_does() {
    let tertiary = |lanes: u8, level: u8, wrong: u8| {
        with_ways(network([0.0, 0.0], 0), move |_, w| {
            w.road_class = RoadClass::Tertiary as u8;
            w.lanes = lanes;
            w.level = level;
            w.flags3 |= wrong;
            w.maxspeed_fwd = 50.0;
            w.maxspeed_bwd = 50.0;
        })
    };
    // Two lanes on a tertiary read moderate; doubled, four lanes read busy.
    // The level the map stored says which way the street was counted.
    assert_eq!(crossings::way_facts(&tertiary(2, MODERATE, 0), 0).lanes, Some(2), "two-way");
    assert_eq!(
        crossings::way_facts(&tertiary(2, BUSY, 0), 0).lanes,
        Some(4),
        "one-way, bikes allowed against it"
    );
    assert_eq!(crossings::way_facts(&tertiary(2, BUSY, graph::W3_WRONG_BWD), 0).lanes, Some(4), "one-way");
    // Bikes kept off one direction for another reason: the level says two-way.
    assert_eq!(crossings::way_facts(&tertiary(2, MODERATE, graph::W3_WRONG_BWD), 0).lanes, Some(2));
    assert_eq!(crossings::way_facts(&tertiary(0, MODERATE, graph::W3_WRONG_BWD), 0).lanes, None);
}

#[test]
fn a_divided_street_reads_its_busiest_carriageway_counted_both_ways() {
    // Kind 10: a second primary carriageway 10 m over, the other way. Each
    // carriageway is a one-way of 2 lanes, which reads as 4; the street is
    // the busiest of them, not their sum.
    let g = with_ways(network([0.0, 0.0], 10), |i, w| {
        w.lanes = 2;
        w.level = BUSY;
        w.flags3 |= if i == 0 { graph::W3_WRONG_BWD } else { graph::W3_WRONG_FWD };
        w.maxspeed_fwd = if i == 0 { 40.0 } else { 56.0 };
        w.maxspeed_bwd = f32::NAN;
        w.road_class = if i == 0 { RoadClass::Primary } else { RoadClass::Secondary } as u8;
    });
    // Highest class first: the primary's own speed.
    assert_eq!(
        facts(&g),
        crossings::Facts {
            class: "primary",
            lanes: Some(4),
            maxspeed: Some(40.0)
        }
    );
    // Same class: more lanes first, then speed.
    let g = with_ways(g, |i, w| {
        w.road_class = RoadClass::Primary as u8;
        w.lanes = if i == 0 { 3 } else { 2 };
    });
    assert_eq!(
        facts(&g),
        crossings::Facts {
            class: "primary",
            lanes: Some(6),
            maxspeed: Some(40.0)
        }
    );
    let g = with_ways(g, |_, w| w.lanes = 2);
    assert_eq!(
        facts(&g),
        crossings::Facts {
            class: "primary",
            lanes: Some(4),
            maxspeed: Some(56.0)
        }
    );
}

/// Car facts for every way, fwd and bwd km/h (0 where cars may not go).
fn with_cars(mut g: Graph, fwd: u8, bwd: u8) -> Graph {
    let cars = vec![
        sidewinder_core::car::CarWay {
            fwd,
            bwd,
            ..Default::default()
        };
        g.ways.len()
    ];
    g.car_ways = Box::leak(cars.into_boxed_slice());
    g
}

#[test]
fn car_facts_say_whether_a_street_is_one_way() {
    let secondary = |wrong: u8| {
        with_ways(network([0.0, 0.0], 0), move |_, w| {
            w.road_class = RoadClass::Secondary as u8;
            w.lanes = 2;
            w.level = BUSY;
            w.flags3 |= wrong;
            w.maxspeed_fwd = 50.0;
            w.maxspeed_bwd = 50.0;
        })
    };
    let lanes = |g: &Graph| crossings::way_facts(g, 0).lanes;
    // No car facts: the bike directions say. A one-way street with a
    // contraflow bike lane (bikes may go both ways) reads as two-way.
    assert_eq!(lanes(&secondary(graph::W3_WRONG_BWD)), Some(4), "fallback: bikes one way");
    assert_eq!(lanes(&secondary(0)), Some(2), "fallback: contraflow bike lane is missed");
    // Car facts: cars one way is one-way, whatever bikes may do.
    assert_eq!(lanes(&with_cars(secondary(0), 40, 0)), Some(4), "one-way with a contraflow bike lane");
    assert_eq!(lanes(&with_cars(secondary(0), 0, 40)), Some(4), "one-way, drawn the other way");
    // Cars both ways is two-way, whatever the bikes' wrong-way bits.
    assert_eq!(lanes(&with_cars(secondary(graph::W3_WRONG_BWD), 40, 40)), Some(2), "two-way for cars");
    // A way with no car record (a footway-like arm, or one cars can't use) falls back.
    let mut g = with_cars(secondary(graph::W3_WRONG_BWD), 40, 40);
    g.car_ways = &[];
    assert_eq!(lanes(&g), Some(4));
    // A roundabout that cars go round one way isn't necessarily tagged oneway.
    let round = with_ways(secondary(0), |_, w| w.flags |= graph::W_ROUNDABOUT);
    assert_eq!(lanes(&with_cars(round, 40, 0)), Some(2));
    // Untagged lanes stay null.
    let none = with_ways(secondary(0), |_, w| w.lanes = 0);
    assert_eq!(lanes(&with_cars(none, 40, 0)), None);
}
