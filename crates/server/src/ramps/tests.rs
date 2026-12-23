use crate::shape::Crossing;
use crate::support::Network;
use crate::*;
use sidewinder_core::graph;
use sidewinder_core::kinds as tags;
use sidewinder_core::kinds::{BUSY, N_CROSSING, RoadClass};
use sidewinder_core::search::SearchControl;

fn network(marked: bool, direction: u8, own_ref: bool) -> Graph {
    let mut n = Network::new(&[[-100000, 0], [0, 0], [100000, 0], [0, -100000], [0, 100000], [100000, 100000]]);
    n.flags[1] = N_CROSSING;
    for (a, b) in [(0, 1), (1, 2)] {
        n.edge(a, b).way.road_class = RoadClass::Footway as u8;
    }
    for (a, b) in [(3, 1), (1, 4), (4, 5)] {
        let w = &mut n.edge(a, b).way;
        w.road_class = RoadClass::Motorway as u8;
        w.link = u8::from(a != 4);
        w.level = BUSY;
        w.flags = 0;
        w.foot = 0;
        w.flags3 = graph::W3_CLOSED | direction;
        w.ref_ = if a == 4 {
            1
        } else if own_ref {
            2
        } else {
            0
        };
    }
    let mut previous = 0;
    for i in 0..205 {
        let node = n.nodes.len() as u32;
        n.nodes.push([-100000 - (i + 1) * 1000, 0]);
        n.flags.push(0);
        n.edge(previous, node);
        previous = node;
    }
    let mut g = n.build();
    // The two stretches are one OSM ramp way.
    let mut edge_way: Vec<u32> = (0..g.n_edges()).map(|e| g.edge_way(e)).collect();
    edge_way[3] = 2;
    g.set_v4_edge_way(edge_way.leak());
    g.car_roads = marked;
    g.str_offsets = &[0, 0, 4, 9];
    g.str_bytes = b"I 64US 40";
    g
}

fn without_timing(mut answer: Value) -> Vec<u8> {
    answer["meta"].as_object_mut().unwrap().remove("ms");
    serde_json::to_vec(&answer).unwrap()
}

#[test]
fn flag_routes_and_annotations_and_health_keep_old_maps_unchanged() {
    for marked in [false, true] {
        let app = App::new(Box::leak(Box::new(network(marked, 0, false))));
        let request = json!({"waypoints":[[-0.009,0],[0.009,0]],"mode":"walk","profile":"chill"});
        let old = app.route(&crate::street::read(request.clone()).unwrap()).unwrap();
        let mut off = request.clone();
        off["rampCrossings"] = json!(false);
        assert_eq!(
            without_timing(old.clone()),
            without_timing(app.route(&crate::street::read(off).unwrap()).unwrap())
        );
        let mut on = request;
        on["rampCrossings"] = json!(true);
        let flagged = app.route(&crate::street::read(on).unwrap()).unwrap();
        for field in ["geometry", "steps", "classes", "infra", "distance", "duration"] {
            assert_eq!(old[field], flagged[field], "{field}");
        }
        let ramps: Vec<_> = flagged["crossings"].as_array().unwrap().iter().filter(|c| c["road"] == "ramp").collect();
        assert_eq!(ramps.len(), usize::from(marked), "{flagged}");
        if marked {
            assert_eq!(ramps[0]["ref"], "I 64");
            assert_eq!(ramps[0]["street"], "");
            assert_eq!(ramps[0]["light"], false);
            // The crossed street's facts ride beside the ramp's own.
            assert!(["motorway", "motorway_link"].contains(&ramps[0]["class"].as_str().unwrap()), "{}", ramps[0]);
            assert!(ramps[0].get("lanes").is_some() && ramps[0].get("maxspeed").is_some());
            assert!(ramps[0].get("ramp").is_none(), "old maps lack motor direction");
        } else {
            assert_eq!(without_timing(old.clone()), without_timing(flagged));
        }
        let mut annotation = json!({"line": old["geometry"]["coordinates"], "mode":"walk", "profile":"chill"});
        let old_annotation = app.annotate(&crate::street::read(annotation.clone()).unwrap()).unwrap();
        annotation["rampCrossings"] = json!(false);
        assert_eq!(
            without_timing(old_annotation.clone()),
            without_timing(app.annotate(&crate::street::read(annotation.clone()).unwrap()).unwrap())
        );
        annotation["rampCrossings"] = json!(true);
        let flagged = app.annotate(&crate::street::read(annotation).unwrap()).unwrap();
        assert_eq!(
            flagged["crossings"].as_array().unwrap().iter().filter(|c| c["road"] == "ramp").count(),
            usize::from(marked)
        );
        for c in flagged["crossings"].as_array().unwrap() {
            for key in ["class", "lanes", "maxspeed"] {
                assert!(c.get(key).is_some(), "{key} missing: {c}");
            }
        }
        if !marked {
            assert_eq!(without_timing(old_annotation), without_timing(flagged));
        }
        for coverage in [false, true] {
            for body in [app.health_cache().body(coverage), app.health_cache().public_body(coverage, false)] {
                let health: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(health["maps"][0].get("carRoads"), marked.then_some(&json!(true)));
            }
        }
    }
}

#[test]
fn ramp_refs_and_explicit_oneway_directions() {
    for own in [false, true] {
        for (direction, expected) in [(graph::W3_WRONG_BWD, "on"), (graph::W3_WRONG_FWD, "off")] {
            let g = network(true, direction, own);
            for de in [4, 5, 6, 7] {
                let details = sidewinder_core::crossings::ramp_details(&g, de);
                assert_eq!(details.ref_.as_deref(), Some(if own { "US 40" } else { "I 64" }));
                assert_eq!(details.ramp, Some(expected));
            }
        }
    }
}

#[test]
fn motorway_bridges_and_tunnels_are_not_ramp_crossings() {
    for flag in [graph::W_BRIDGE, graph::W_TUNNEL] {
        let mut g = network(true, 0, false);
        let mut ways: Vec<_> = g.ways_iter().collect();
        for w in &mut ways[2..5] {
            w.flags |= flag;
        }
        g.set_v4_ways(ways.leak());
        let index = CrossingIndex::new(&g);
        assert!(index.ramp_crossings(&g, &[[-0.009, 0.0], [0.009, 0.0]], &[]).is_empty());
    }
}

#[test]
#[ignore = "offline Missouri ramp audit; see bench/ramp_crossings.py"]
fn ramp_crossings_audit() {
    use sidewinder_core::search::sides;
    let path = std::path::PathBuf::from(std::env::var("RAMP_GRAPH").unwrap());
    let requests: Vec<Value> = serde_json::from_slice(&std::fs::read(std::env::var("RAMP_REQUESTS").unwrap()).unwrap()).unwrap();
    let g = Box::leak(Box::new(graph::load(&path).unwrap()));
    let t = Instant::now();
    let index = CrossingIndex::from_graph(g);
    let load_ms = t.elapsed().as_secs_f64() * 1000.0;
    let borrowed_bytes = index.bytes();
    let t = Instant::now();
    index.ramp_crossings(g, &[[-90.3, 38.6], [-90.29, 38.6]], &[]);
    let ramp_build_ms = t.elapsed().as_secs_f64() * 1000.0;
    let ramp_stats = index.ramp_grid_stats();
    let map = Map::indexed(g, index).with_region(path.file_stem().unwrap().to_str().unwrap());
    let app = App::of(map);
    let map = &app.maps[0];
    // Independent price audit: quiet every motorway arm without removing
    // its topology. Compare the actual scalar / sided movement prices.
    let mut muted = g.clone();
    match &mut muted.layout {
        graph::GraphLayout::V4 { ways, .. } => {
            let mut copy = ways.to_vec();
            for w in &mut copy {
                if w.rc() == RoadClass::Motorway {
                    w.level = tags::QUIET;
                }
            }
            *ways = copy.leak();
        }
        graph::GraphLayout::V5 { ways_hot, .. } => {
            let mut copy = ways_hot.to_vec();
            for w in &mut copy {
                if w.rc() == RoadClass::Motorway {
                    w.rc_level_link = (w.rc_level_link & !(0x3 << 5)) | ((tags::QUIET & 0x3) << 5);
                }
            }
            *ways_hot = copy.leak();
        }
    }
    let mut rows = Vec::new();
    for request in requests {
        let mut body: RouteBody = crate::street::read(request["body"].clone()).unwrap();
        let unflagged = app.route(&body).unwrap();
        body.ramp_crossings = true;
        let flagged = app.route(&body).unwrap();
        let mut p = body.street().params.clone();
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        let m = map.metric(&p);
        let a = map.snap(&m, point(body.waypoints[0].coords()).unwrap()).unwrap();
        let b = map.snap(&m, point(body.waypoints.last().unwrap().coords()).unwrap()).unwrap();
        let (r, m) = map.search_capped_controlled(&m, &a, &b, &SearchControl::request()).unwrap();
        let quiet = Metric::lazy(&muted, m.p.clone());
        let mut paid = Vec::new();
        let mut movements = Vec::new();
        for k in 1..r.pieces.len() {
            let (a, b) = (r.pieces[k - 1].de, r.pieces[k].de);
            if !g.out_arcs(g.head(a)).iter().any(|&a| g.way_of(a).rc() == RoadClass::Motorway) {
                continue;
            }
            let price = |metric: &Metric| {
                if r.sides.is_empty() {
                    metric.turn(a, b)
                } else {
                    sides::turn(metric.g, metric, a, r.sides[k - 1], b, r.sides[k])
                }
            };
            let delta = price(&m) - price(&quiet);
            movements.push(json!({"coord":g.coord(g.head(a)),"price":price(&m),"delta":delta,"light":m.turn_signals(g.head(a),a,b),"nodeFlags":g.node_flags[g.head(a) as usize]}));
            if delta > 0.01 {
                paid.push(json!({"coord":g.coord(g.head(a)),"delta":delta,"light":m.turn_signals(g.head(a),a,b),"nodeFlags":g.node_flags[g.head(a) as usize],
                    "crossed": if r.sides.is_empty() { Vec::new() } else { sides::crossed_arms(g,&m,a,r.sides[k-1],b,r.sides[k]).into_iter().map(|d|json!({"way":g.way_of(d).osm_id,"road":g.way_of(d).rc().name(),"link":g.way_of(d).link,"level":g.way_of(d).level})).collect() } }));
            }
        }
        let mut timings = Vec::new();
        if request["guard"] == true && body.street().mode == "bike" && body.street().start == "safer" {
            for i in 0..7 {
                let mut pair = [0.0; 2];
                for enabled in if i % 2 == 0 { [true, false] } else { [false, true] } {
                    body.ramp_crossings = enabled;
                    let t = Instant::now();
                    std::hint::black_box(app.route(&body).unwrap());
                    pair[usize::from(enabled)] = t.elapsed().as_secs_f64() * 1000.0;
                }
                timings.push(pair);
            }
        }
        let annotation: AnnotateBody =
            crate::street::read(json!({"line":unflagged["geometry"]["coordinates"],"mode":body.street().mode,"profile":body.street().start})).unwrap();
        let annotated = app.annotate(&annotation).unwrap();
        let mut on_annotation = annotation;
        on_annotation.ramp_crossings = true;
        let flagged_annotation = app.annotate(&on_annotation).unwrap();
        let points: Vec<[f64; 2]> = serde_json::from_value::<Vec<Vec<f64>>>(unflagged["geometry"]["coordinates"].clone())
            .unwrap()
            .iter()
            .map(|p| [p[0], p[1]])
            .collect();
        let mut matched = sidewinder_core::matching::match_line(g, &m, &map.snapper, &points, &SearchControl::request(), None).unwrap();
        ramps::walking_sides(g, &m, &mut matched.runs);
        let canonical = if m.p.foot && m.p.sides {
            sides::along_routes(g, &m, &[&r], &a, &b)
        } else {
            None
        };
        let match_debug = json!({"route_weight":r.weight,"canonical_weight":canonical.as_ref().map(|f|f.weight),"canonical_sides":canonical.map(|f|f.sides),
            "start_choices":sides::snap_sides(g,&a,a.original.unwrap_or(a.point),r.pieces[0].de),
            "end_choices":sides::snap_sides(g,&b,b.original.unwrap_or(b.point),r.pieces.last().unwrap().de),
            "matched_start_choices":matched.runs.first().map(|r|sides::snap_sides(g,&r.start,r.start.original.unwrap_or(r.start.point),r.route.pieces[0].de)),
            "matched_end_choices":matched.runs.last().map(|r|sides::snap_sides(g,&r.end,r.end.original.unwrap_or(r.end.point),r.route.pieces.last().unwrap().de)),
            "route_des":r.pieces.iter().map(|p| p.de).collect::<Vec<_>>(), "route_sides":r.sides,
            "matched_des":matched.runs.iter().flat_map(|r| r.route.pieces.iter().map(|p|p.de)).collect::<Vec<_>>(),
            "matched_sides":matched.runs.iter().flat_map(|r|r.route.sides.iter()).collect::<Vec<_>>(),
            "matched_junctions":matched.runs.iter().flat_map(|r|ramps::junctions(g,&m,&r.route,&map.crossings)).map(|c|json!({"coord":c.coord,"way":c.ramp.as_ref().unwrap().way,"light":c.light})).collect::<Vec<_>>()});
        let junctions: Vec<_> = ramps::junctions(g, &m, &r, &map.crossings)
            .iter()
            .map(|c| json!({"coord":c.coord,"street":c.street,"light":c.light,"details":c.ramp}))
            .collect();
        rows.push(
            json!({"match_debug":match_debug,"movements":movements,"junctions":junctions,"name":request["name"],"body":request["body"],"answer":unflagged,"flagged":flagged,"annotated":annotated,"flagged_annotation":flagged_annotation,"paid":paid,"timings":timings}),
        );
    }
    std::fs::write(std::env::var("RAMP_OUTPUT").unwrap(), serde_json::to_vec(&json!({"load_ms":load_ms,"borrowed_bytes":borrowed_bytes,"ramp_build_ms":ramp_build_ms,"ramp_entries":ramp_stats.0,"ramp_bytes":ramp_stats.1,"rows":rows})).unwrap()).unwrap();
}

fn motor(n: &mut Network, a: u32, b: u32, link: u8, reference: u32) {
    let w = &mut n.edge(a, b).way;
    w.road_class = RoadClass::Motorway as u8;
    w.level = BUSY;
    w.link = link;
    w.ref_ = reference;
    w.flags = 0;
    w.foot = 0;
    w.flags3 = graph::W3_CLOSED | graph::W3_WRONG_BWD;
}

#[test]
fn nearby_unnamed_ramps_keep_their_own_ref_and_light() {
    let mut n = Network::new(&[
        [0, -100000],
        [0, 100000],
        [3000, -100000],
        [3000, 100000],
        [100000, 100000],
        [103000, 100000],
        [3000, 0],
    ]);
    motor(&mut n, 0, 1, 1, 0);
    motor(&mut n, 2, 3, 1, 0);
    motor(&mut n, 1, 4, 0, 1);
    motor(&mut n, 3, 5, 0, 2);
    n.flags[6] = tags::N_SIGNALS;
    let mut g = n.build();
    g.car_roads = true;
    g.str_offsets = &[0, 0, 4, 8];
    g.str_bytes = b"I 64I 70";
    let line = &[[-0.001, 0.0], [0.0013, 0.0]];
    let hits = CrossingIndex::new(&g).ramp_crossings(&g, line, &[]);
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert_eq!(hits[0].ramp.as_ref().unwrap().ref_.as_deref(), Some("I 64"));
    assert!(!hits[0].light);
    assert_eq!(hits[1].ramp.as_ref().unwrap().ref_.as_deref(), Some("I 70"));
    assert!(hits[1].light);
}

#[test]
fn split_rejoining_exit_is_off_in_both_way_orders() {
    for reverse in [false, true] {
        let mut n = Network::new(&[[0, 0], [10000, 0], [0, 10000], [0, 20000], [10000, 20000]]);
        for (a, b, link, reference) in [(0, 1, 1, 0), (2, 0, 1, 0), (2, 1, 1, 0), (3, 2, 1, 0), (3, 4, 0, 1)] {
            motor(&mut n, if reverse { b } else { a }, if reverse { a } else { b }, link, reference);
            if reverse {
                n.streets.last_mut().unwrap().way.flags3 = graph::W3_CLOSED | graph::W3_WRONG_FWD;
            }
        }
        let mut g = n.build();
        g.str_offsets = &[0, 0, 4];
        g.str_bytes = b"I 64";
        assert_eq!(sidewinder_core::crossings::ramp_details(&g, 0).ramp, Some("off"));
    }
}

#[test]
fn nearby_opposite_ramp_directions_are_separate() {
    let g = network(true, graph::W3_WRONG_BWD, true);
    let make = |x, direction| {
        let mut ramp = sidewinder_core::crossings::ramp_details(&g, 4);
        ramp.ramp = Some(direction);
        Crossing {
            index: 1,
            coord: [x, 0.0],
            street: String::new(),
            light: false,
            stop: None,
            kind: "cross",
            level: tags::BUSY,
            facts: Default::default(),
            ramp: Some(ramp),
            ramp_junction: false,
        }
    };
    let grouped = ramps::group(vec![make(0.0, "off"), make(0.0003, "on")], &[[-0.001, 0.0], [0.0, 0.0], [0.0013, 0.0]]);
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped[0].ramp.as_ref().unwrap().ramp, Some("off"));
    assert_eq!(grouped[1].ramp.as_ref().unwrap().ramp, Some("on"));
}

#[test]
fn annotate_keeps_the_sided_walks_ramp_crossing() {
    let mut n = Network::new(&[[-100000, 0], [0, 0], [100000, 0], [200000, 0], [100000, 20000], [200000, -20000]]);
    for (a, b) in [(0, 1), (1, 2), (2, 3)] {
        let w = &mut n.edge(a, b).way;
        w.road_class = RoadClass::Residential as u8;
        w.level = tags::BUSY;
    }
    motor(&mut n, 1, 4, 1, 0);
    motor(&mut n, 2, 5, 1, 0);
    let mut previous = 0;
    for i in 0..205 {
        let node = n.nodes.len() as u32;
        n.nodes.push([-100000 - (i + 1) * 1000, 0]);
        n.flags.push(0);
        n.edge(previous, node);
        previous = node;
    }
    let mut g = n.build();
    g.car_roads = true;
    let app = App::new(Box::leak(Box::new(g)));
    // Both ends 11 m north of the street: the walk keeps its north side and
    // crosses the first ramp. From the street's own line either side would
    // do, and crossing the street at the first junction ties with crossing
    // the ramp, so which one came back was the search's tie-break.
    let route = app
        .route(&crate::street::read(json!({"waypoints":[[-0.009,0.0001],[0.019,0.0001]],"mode":"walk","rampCrossings":true})).unwrap())
        .unwrap();
    let annotation = app
        .annotate(&crate::street::read(json!({"line":route["geometry"]["coordinates"],"mode":"walk","rampCrossings":true})).unwrap())
        .unwrap();
    let ramps = |v: &Value| {
        v["crossings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c.get("road").is_some())
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(!ramps(&route).is_empty(), "{route}");
    assert_eq!(ramps(&route), ramps(&annotation));
}

#[test]
fn same_ramp_crossings_keep_identity_and_model_control() {
    let g = network(true, graph::W3_WRONG_BWD, true);
    for reverse in [false, true] {
        let make = |x, light, model, way| {
            let mut ramp = sidewinder_core::crossings::ramp_details(&g, 4);
            ramp.way = (0, way);
            Crossing {
                index: 1,
                coord: [x, 0.0],
                street: String::new(),
                light,
                stop: None,
                kind: "cross",
                level: tags::BUSY,
                facts: Default::default(),
                ramp: Some(ramp),
                ramp_junction: model,
            }
        };
        let mut hits = vec![make(0.0, true, false, 1), make(0.0, false, true, 1)];
        if reverse {
            hits.reverse();
        }
        hits.extend([make(0.0, false, true, 2), make(0.0003, true, true, 1)]);
        let grouped = ramps::group(hits, &[[-0.001, 0.0], [0.0, 0.0], [0.0013, 0.0]]);
        assert_eq!(grouped.len(), 3);
        assert!(!grouped[0].light, "geometric light must not erase the model's unlit movement");
        assert!(grouped[2].light, "another crossing of that way keeps its own control");
    }
}

#[test]
fn ramp_direction_is_omitted_for_unknown_or_conflicting_ends() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0], [30000, 0]]);
    motor(&mut n, 0, 1, 1, 0);
    motor(&mut n, 1, 2, 1, 0);
    motor(&mut n, 2, 3, 0, 0);
    n.streets[1].way.flags3 = graph::W3_CLOSED; // old graph: no motor direction
    assert_eq!(sidewinder_core::crossings::ramp_details(&n.build(), 0).ramp, None);
    let mut n = Network::new(&[[0, 0], [10000, 0], [-10000, 0], [20000, 0]]);
    motor(&mut n, 0, 1, 1, 0);
    motor(&mut n, 2, 0, 0, 0);
    motor(&mut n, 1, 3, 0, 0);
    assert_eq!(sidewinder_core::crossings::ramp_details(&n.build(), 0).ramp, None);
}
