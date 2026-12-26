//! A real, small graph: Tower Grove Park and South Grand in St. Louis,
//! cut from Geofabrik's Missouri extract (tests/fixtures/tower-grove.osm.pbf;
//! OpenStreetMap data, ODbL).

use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::instructions::{self, CONTINUE_ON_STREET, FINISH};
use sidewinder_core::kinds::BUSY;
use sidewinder_core::plan::Planner;
use sidewinder_core::snap::Snapper;
use std::path::PathBuf;

fn pbf() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf")
}

fn fixture() -> &'static sidewinder_core::graph::Graph {
    use std::sync::OnceLock;
    static G: OnceLock<sidewinder_core::graph::Graph> = OnceLock::new();
    G.get_or_init(|| {
        let ex = sidewinder_build::osm::Extract::read(&pbf(), &std::env::temp_dir()).expect("read the fixture");
        sidewinder_build::build(ex, None).expect("build the fixture").0
    })
}

#[test]
fn builds_the_neighbourhood() {
    let g = fixture();
    assert!(
        g.n_nodes() > 5_000 && g.n_edges() > 8_000,
        "{} junctions, {} stretches",
        g.n_nodes(),
        g.n_edges()
    );
    let mut seen = vec![false; g.n_ways()];
    let mut next = 0;
    for e in 0..g.n_edges() {
        let way = g.edge_way(e);
        if !seen[way as usize] {
            assert_eq!(way, next, "ways follow their first spatial stretch");
            seen[way as usize] = true;
            next += 1;
        }
    }
}

/// Hash geometry-dependent weights and turns in a fixed order.
fn weight_fingerprint(g: &sidewinder_core::graph::Graph) -> u64 {
    // Built-in profiles, in a fixed order.
    const BUILTINS: [&str; 7] = ["scofflaw", "safer", "direct", "explore", "walk-direct", "walk-explore", "walk-chill"];
    // FNV-1a 64, explicit little-endian integers, no platform/default hasher.
    // Round finite weights to 1e-3 cost units; reserve MAX for inaccessible.
    let mut hash = 0xcbf29ce484222325u64;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
        }
    };
    feed(&(g.n_edges() as u64).to_le_bytes());
    for name in BUILTINS {
        feed(name.as_bytes());
        feed(&[0]);
        let m = Metric::cached(g, Params::builtin(name, None).unwrap());
        for de in 0..g.n_edges() as u32 * 2 {
            let w = m.weight(de);
            assert!(!w.is_nan() && w >= 0.0, "{name}, direction {de}: invalid weight {w}");
            let rounded = if w.is_finite() { (f64::from(w) * 1000.0).round() as u64 } else { u64::MAX };
            feed(&rounded.to_le_bytes());
        }
        // Every turn, in out_arcs order, crossings included.
        let mut turns = Vec::new();
        for de in 0..g.n_edges() as u32 * 2 {
            m.turns_from(de, &mut turns);
            for &t in &turns {
                assert!(!t.is_nan() && t >= 0.0, "{name}, turn from {de}: invalid cost {t}");
                let rounded = if t.is_finite() { (f64::from(t) * 1000.0).round() as u64 } else { u64::MAX };
                feed(&rounded.to_le_bytes());
            }
        }
    }
    hash
}

/// Both topology and prices contribute to this fingerprint. Car roads change
/// the rebuilt fixture, not prices on existing graphs (checked separately).
///
/// The fingerprint also feeds each model's name. Re-recorded after renaming
/// calm, alleycat and walk-local to safer, scofflaw and walk-chill: with
/// the old names, through their aliases, it matches the previous
/// 0xda89_bb59_ba16_e6ee, confirming no weight or turn changed.
/// Re-recorded for 1.0.1: Explore's unlit left across busy traffic
/// costs 45 s, not 20 (it was 0xecb6_7a45_8916_489d).
/// Re-recorded for 1.4.1: Chill and Explore prefer a sidewalk beside a
/// quiet street (`sidewalk_factor`, `quiet_unmarked_crossings`); it was
/// 0x369a_abf6_7630_cf6d. Their changes sit behind new fields left out of
/// every other model's JSON, so no stored key or weights version moves.
/// Re-recorded for 1.5.0: Explore by bike's turns cost 6 s, not
/// nothing, and its busy riding counts 0.8 (it was 0x5113_e070_86c8_11b5).
/// Re-recorded after dropping the gh-* built-in models from `BUILTINS`
/// (it was 0xb2f8_34e0_492b_4ec3).
/// WEIGHTS_VERSION stays at 11 for 3.5.0 street-character routing (`SWCHAR01`)
/// and 3.5.3 multi-lane tertiary / car-free street support (`wide_tertiary_factor`
/// is omitted from JSON at neutral default 1.0, so non-Safer keys stay unchanged
/// and existing Safer `.w` files bound 3.5.3 Safer at λ = 1 until rebuilt;
/// `WF_CAR_FREE` is zero on existing graphs and activates on rebuilt graphs).
#[test]
fn weights_match_the_recorded_version() {
    use sidewinder_core::cost::WEIGHTS_VERSION;
    assert_eq!((WEIGHTS_VERSION, weight_fingerprint(fixture())), (11, 0x4c47_a056_fdd8_3371));
}

/// On foot, a sidewalk mapped beside a quiet street is walked rather than
/// the street's roadway (Roger Place and Hartford Street to 3974 Hartford):
/// its two unmarked crosswalks over quiet streets used to cost Chill and
/// Explore more than walking down the middle of Roger Place. Without the
/// two settings Chill still walks the roadway, so this is what changed it.
#[test]
fn walks_take_the_sidewalk_beside_a_quiet_street() {
    use sidewinder_core::kinds::RoadClass;
    let g = fixture();
    let snapper = Snapper::new(g);
    let roadway = |model: &str, params: Option<&str>| -> f64 {
        let m = Metric::cached(g, Params::builtin(model, params).unwrap());
        let r = Planner::new(g, &m, &snapper).plan([-90.2541, 38.6034], [-90.252413, 38.602544]).unwrap();
        assert!((200.0..260.0).contains(&r.distance), "{model}: {} m", r.distance);
        r.pieces.iter().filter(|p| g.way_of(p.de).rc() == RoadClass::Residential).map(|p| p.len).sum()
    };
    for model in ["walk-chill", "walk-direct", "walk-explore"] {
        assert_eq!(roadway(model, None), 0.0, "{model} walks in Roger Place");
    }
    let before = r#"{"sidewalk_factor": 1, "quiet_unmarked_crossings": false}"#;
    assert!(roadway("walk-chill", Some(before)) > 40.0);
}

/// Build the same tower-grove PBF with the supplied 0.26.0 binary first.
#[test]
#[ignore = "needs SIDEWINDER_BASE_FIXTURE built by the unchanged 0.26.0 binary"]
// Recorded under the names before the rename: with the new ones it is another number.
fn old_map_keeps_the_recorded_weights_and_turns() {
    let path = std::env::var("SIDEWINDER_BASE_FIXTURE").unwrap();
    let g = sidewinder_core::graph::load(std::path::Path::new(&path)).unwrap();
    assert_eq!((sidewinder_core::cost::WEIGHTS_VERSION, weight_fingerprint(&g)), (11, 0x7489_1185_7c37_3d0a));
}

#[test]
fn round_trips_through_the_file() {
    let g = fixture();
    let dir = std::env::temp_dir().join(format!("sidewinder-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("tg.swmap");
    sidewinder_core::graph::save(g, &path).unwrap();
    let back = sidewinder_core::graph::load(&path).unwrap();
    assert_eq!((back.n_nodes(), back.n_edges(), back.geom.len()), (g.n_nodes(), g.n_edges(), g.geom.len()));
    assert_eq!(back.name(back.way_cold(10).name), g.name(g.way_cold(10).name));
    assert_eq!(back.turn_bans, g.turn_bans);
    assert_eq!(
        bytemuck::cast_slice::<_, u8>(back.riding_speeds),
        bytemuck::cast_slice::<_, u8>(g.riding_speeds)
    );
    assert_eq!(back.node_flags, g.node_flags);
    assert_eq!(back.coverage, g.coverage);
    assert_eq!(back.coverage_bbox, g.coverage_bbox);
    assert_eq!(back.area, g.area);
    assert_eq!(back.cross_streets, g.cross_streets);
    assert_eq!(back.cross_bridges, g.cross_bridges);
    assert_eq!(back.cross_lights, g.cross_lights);
    // The stop grid and the signals-near-junctions bits, as a scan gives them.
    assert_eq!(back.cross_stops, sidewinder_core::crossings::Index::new(g).stops());
    assert_eq!(
        back.near_signals,
        sidewinder_core::cost::signals_within(g, sidewinder_core::cost::SIGNAL_RADIUS_M).as_slice()
    );
    assert_eq!(back.near_signals.len(), g.n_nodes().div_ceil(32));
    assert_eq!(back.meta()["near_signals"]["rules"], sidewinder_core::cost::SIGNAL_RULES);
    let scan = sidewinder_core::crossings::Index::new(g);
    assert_eq!(scan.lists(), sidewinder_core::crossings::Index::from_graph(&back).lists());
    assert_eq!(sidewinder_core::crossings::Index::from_graph(&back).bytes(), 0);
    // ...and lent back at load, the same as a scan.
    let lent = sidewinder_core::crossings::Index::from_graph(&back);
    assert_eq!(lent.stops(), scan.stops());
    assert_eq!(lent.stop_bytes(), 0);
    let radius = sidewinder_core::cost::SIGNAL_RADIUS_M;
    assert_eq!(
        *sidewinder_core::cost::nearby_signals(&back, radius),
        sidewinder_core::cost::signals_within(g, radius)
    );
    assert_eq!(
        sidewinder_core::coverage::Coverage::new(g).to_json(),
        sidewinder_core::coverage::Coverage::from_graph(&back).to_json()
    );
}

/// A map built under crossing grids 1 lends its three grids
/// and has its stops and signals worked out at load, the same as a scan.
/// A map built with an older `crossing_grids` version rescans its grids and
/// signals at load, matching a fresh scan.
#[test]
fn a_map_from_before_the_stored_stops_scans_them() {
    let g = fixture();
    let dir = std::env::temp_dir().join(format!("sidewinder-grids1-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("now.swmap");
    sidewinder_core::graph::save(g, &path).unwrap();
    let sections = sidewinder_core::sections::read(&path, sidewinder_core::graph::MAGIC).unwrap();
    let mut meta: serde_json::Value = serde_json::from_slice(sections.iter().find(|s| s.0 == "meta").unwrap().1).unwrap();
    meta["crossing_grids"] = serde_json::json!(1);
    meta.as_object_mut().unwrap().remove("near_signals");
    let meta = serde_json::to_vec(&meta).unwrap();
    let old: Vec<(&str, &[u8])> = sections
        .iter()
        .filter(|(name, _)| !["cross_stops", "near_signals"].contains(&name.as_str()))
        .map(|(name, bytes)| (name.as_str(), if name == "meta" { &meta[..] } else { *bytes }))
        .collect();
    let path = dir.join("grids1.swmap");
    sidewinder_core::sections::write(&path, sidewinder_core::graph::MAGIC, &old).unwrap();
    let back = sidewinder_core::graph::load(&path).unwrap();
    let lent = sidewinder_core::crossings::Index::from_graph(&back);
    let scan = sidewinder_core::crossings::Index::new(g);
    assert_eq!(lent.lists(), scan.lists());
    assert!(lent.bytes() > 0, "stale crossing_grids version triggers a rescan");
    assert_eq!(lent.stops(), scan.stops());
    assert_eq!(lent.stop_bytes() > 0, !scan.stops().is_empty(), "the stops are scanned");
    let radius = sidewinder_core::cost::SIGNAL_RADIUS_M;
    assert_eq!(
        *sidewinder_core::cost::nearby_signals(&back, radius),
        sidewinder_core::cost::signals_within(g, radius)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reads_the_fixtures_restrictions() {
    let ex = sidewinder_build::osm::Extract::read(&pbf(), &std::env::temp_dir()).unwrap();
    let read = ex.restrictions.len();
    let (g, stats) = sidewinder_build::build(ex, None).unwrap();
    let stats = stats.restrictions;
    eprintln!("Tower Grove: {read} restrictions, {stats:?}, {} banned turns", g.turn_bans.len());
    assert_eq!(stats.used + stats.skipped() + stats.via.used + stats.via.skipped(), read);
    assert!(read > 0 && stats.used > 0);
    assert!(g.turn_bans.windows(2).all(|w| w[0] < w[1]));
    for &[a, b] in g.turn_bans {
        assert_eq!(g.head(a), g.tail(b));
        assert_ne!(g.node_flags[g.head(a) as usize] & u32::from(sidewinder_core::kinds::N_TURN_BAN), 0);
    }
}

#[test]
fn loads_a_graph_without_the_optional_turn_bans_section() {
    let g = fixture();
    let dir = std::env::temp_dir().join(format!("sidewinder-old-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("with.swmap");
    sidewinder_core::graph::save(g, &path).unwrap();
    let sections = sidewinder_core::sections::read(&path, sidewinder_core::graph::MAGIC).unwrap();
    let mut meta: serde_json::Value = serde_json::from_slice(sections["meta"]).unwrap();
    meta.as_object_mut().unwrap().remove("crossing_grids");
    let meta_bytes = serde_json::to_vec(&meta).unwrap();
    let flags: Vec<u32> = g.node_flags.iter().map(|f| f & !u32::from(sidewinder_core::kinds::N_TURN_BAN)).collect();
    let old: Vec<(&str, &[u8])> = sections
        .iter()
        .filter(|(name, _)| {
            ![
                "coverage",
                "coverage_bbox",
                "area",
                "cross_streets",
                "cross_bridges",
                "cross_lights",
                "cross_stops",
                "near_signals",
                "turn_bans",
                "riding_speeds",
                "facility_facts",
                "street_context",
                "context_geom",
                "via_states",
                "via_turns",
                "via_back",
                "via_clones",
            ]
            .contains(&name.as_str())
        })
        .map(|(name, bytes)| {
            (
                name.as_str(),
                if name == "node_flags" {
                    bytemuck::cast_slice(&flags)
                } else if name == "meta" {
                    &meta_bytes[..]
                } else {
                    *bytes
                },
            )
        })
        .collect();
    let path = dir.join("without.swmap");
    sidewinder_core::sections::write(&path, sidewinder_core::graph::MAGIC, &old).unwrap();
    let back = sidewinder_core::graph::load(&path).unwrap();
    assert!(back.turn_bans.is_empty());
    assert!(back.via_states.is_empty() && !back.has_via_bans());
    assert!(back.riding_speeds.is_empty());
    assert!(back.facility_facts.is_empty());
    assert!(back.street_context.is_empty() && back.context_geom.is_empty());
    assert!(back.coverage.is_empty() && back.coverage_bbox.is_empty() && back.area.is_empty());
    assert!(back.cross_streets.is_empty() && back.cross_bridges.is_empty() && back.cross_lights.is_empty());
    assert!(back.cross_stops.is_empty() && back.near_signals.is_empty());
    assert_eq!(
        sidewinder_core::coverage::Coverage::new(g).to_json(),
        sidewinder_core::coverage::Coverage::from_graph(&back).to_json()
    );
    assert_eq!(
        sidewinder_core::crossings::Index::new(&back).lists(),
        sidewinder_core::crossings::Index::from_graph(&back).lists()
    );
    assert_eq!(back.n_edges(), g.n_edges());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn writes_what_graph_save_writes() {
    // The build writes the file itself, a section at a time: it must come out
    // exactly as graph::save writes the same graph, snapping index and all.
    let dir = std::env::temp_dir().join(format!("sidewinder-save-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ex = sidewinder_build::osm::Extract::read(&pbf(), &dir).unwrap();
    let built = dir.join("built.swmap");
    let area = [[385, -904, -900], [386, -902, -900]];
    let (g, _) =
        sidewinder_build::build::build_file_with_area(ex, None, serde_json::json!({"source": "tower-grove", "region": "fixture"}), &area, &[], &built).unwrap();
    assert_eq!(g.area, area);
    assert!(!g.cross_streets.is_empty());
    assert!(!g.cross_lights.is_empty());
    assert!(!g.coverage.is_empty());
    assert_eq!(g.meta()["region"], "fixture");
    let saved = dir.join("saved.swmap");
    let mut meta = g.meta();
    meta.as_object_mut().unwrap().remove("crossing_grids");
    let meta_bytes: &'static [u8] = serde_json::to_vec(&meta).unwrap().leak();
    sidewinder_core::graph::save(
        &sidewinder_core::graph::Graph {
            meta: meta_bytes,
            snap: &[],
            coverage: &[],
            coverage_bbox: &[],
            cross_streets: &[],
            cross_bridges: &[],
            cross_lights: &[],
            cross_stops: &[],
            near_signals: &[],
            ..g
        },
        &saved,
    )
    .unwrap();
    let (a, b) = (std::fs::read(&built).unwrap(), std::fs::read(&saved).unwrap());
    assert!(a == b, "the build wrote {} bytes, graph::save {}", a.len(), b.len());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn routes_a_calm_trip_with_turns() {
    let g = fixture();
    let m = Metric::new(g, Params::builtin("safer", None).unwrap());
    let snapper = Snapper::new(g);
    let mut p = Planner::new(g, &m, &snapper);
    // Grand & Arsenal to the west side of Tower Grove Park.
    let r = p.plan([-90.2432, 38.6036], [-90.2600, 38.6080]).unwrap();
    assert!((1500.0..2600.0).contains(&r.distance), "{} m", r.distance);
    let ins = instructions::instructions(g, &m, &r);
    assert_eq!(ins.first().unwrap().sign, CONTINUE_ON_STREET);
    assert_eq!(ins.last().unwrap().sign, FINISH);
    assert!(ins.len() >= 3);
    // Calm keeps off Grand, the busy street the trip starts on.
    let busy: f64 = r.pieces.iter().filter(|pc| g.way_of(pc.de).level == BUSY).map(|pc| pc.len).sum();
    assert!(busy / r.distance < 0.1, "{:.0}% busy", busy / r.distance * 100.0);
}

#[test]
fn a_trip_from_a_junction_sets_off_on_the_street_it_takes() {
    // Fairview & Bent to Connecticut Street. The start snaps to the end of
    // a stretch of Fairview; the route's first piece is that stretch, of no
    // length. Told, it gave "Continue onto Fairview Avenue" (0 m), then
    // "Turn right onto Bent Avenue", a turn judged against a made-up heading.
    // The route keeps the piece; its steps leave it out.
    let g = fixture();
    let m = Metric::new(g, Params::builtin("safer", None).unwrap());
    let snapper = Snapper::new(g);
    let mut p = Planner::new(g, &m, &snapper);
    let r = p.plan_capped([-90.259093, 38.5960969], [-90.2583864, 38.6013487]).unwrap();
    assert!(r.pieces.first().unwrap().len < 0.01, "the snap's own stretch comes first");
    let ins = instructions::instructions(g, &m, &r);
    assert_eq!(ins[0].text(), "Continue onto Bent Avenue");
    assert!(ins[0].distance > 0.0);
    assert!(
        ins.iter().all(|i| !i.name.contains("Fairview")),
        "{:?}",
        ins.iter().map(|i| i.text()).collect::<Vec<_>>()
    );
    // The steps still cover the whole line, its length and its time.
    assert_eq!(ins[0].from, 0);
    assert_eq!(ins[ins.len() - 2].to, r.coords.len() - 1);
    assert!((ins.iter().map(|i| i.distance).sum::<f64>() - r.distance).abs() < 1e-6);
    assert!((ins.iter().map(|i| i.time).sum::<f64>() - r.time).abs() < 1e-6);
}

#[test]
fn refuses_points_far_from_any_street() {
    let g = fixture();
    let m = Metric::new(g, Params::builtin("safer", None).unwrap());
    let snapper = Snapper::new(g);
    let mut p = Planner::new(g, &m, &snapper);
    assert!(p.plan([-90.2432, 38.6036], [-90.0, 38.0]).is_err());
}

#[test]
fn hierarchy_potentials_change_the_work_not_the_routes() {
    use sidewinder_core::hierarchy::{self, Junctions, OrderParams, Pool, weights};
    let g = fixture();
    let p = Params::builtin("safer", None).unwrap();
    let dir = std::env::temp_dir().join(format!("sidewinder-hier-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let hier = dir.join("tg.swmap.hier");
    let j = Junctions::of(g);
    let order = hierarchy::junction_order(&j, &OrderParams::default());
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    h.write(&hier, &serde_json::json!({"graph": hierarchy::stamp_of(g)})).unwrap();
    let loaded = hierarchy::load(&hier, g).unwrap();
    let profile = weights::Profile::of(g, "safer", &p);
    let c = weights::customize(g, &loaded.hierarchy, loaded.down.as_ref().unwrap(), &profile);
    weights::write(&weights::path_for(&hier, &profile), g, loaded.id(), &profile, &c, &serde_json::json!({})).unwrap();
    let pool = Pool::load(&hier, g).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let snapper = Snapper::new(g);
    let points = [
        [-90.2432, 38.6036],
        [-90.2600, 38.6080],
        [-90.2650, 38.6110],
        [-90.2450, 38.6120],
        [-90.2550, 38.5990],
    ];
    // Safer as it comes, and with settings that make some stretches cheaper than Safer does.
    for settings in ["{}", r#"{"cargo": true, "hills": "avoid", "hills_strength": 2}"#] {
        let q = Params::builtin("safer", Some(settings)).unwrap();
        let plain = Metric::new(g, q.clone());
        let fast = Metric::new(g, q.clone()).with_potential(pool.potential_for(g, &q));
        assert!(fast.potential.is_some(), "hierarchy for Safer serves Safer with settings");
        let (mut work_plain, mut work_fast) = (0, 0);
        for a in points {
            for b in points {
                if a == b {
                    continue;
                }
                let r1 = Planner::new(g, &plain, &snapper).plan(a, b).unwrap();
                let r2 = Planner::new(g, &fast, &snapper).plan(a, b).unwrap();
                assert!(
                    (r1.weight - r2.weight).abs() <= 1e-3 * r1.weight,
                    "{settings} {a:?} -> {b:?}: {} vs {}",
                    r1.weight,
                    r2.weight
                );
                (work_plain, work_fast) = (work_plain + r1.settled, work_fast + r2.settled);
            }
        }
        assert!(work_fast < work_plain, "{settings}: {work_fast} settled with potential, {work_plain} without");
    }
    // Weights for another model aren't used.
    let direct = Params::builtin("direct", None).unwrap();
    assert!(pool.potential_for(g, &direct).is_none());
}

#[test]
fn map_areas_for_walks() {
    use sidewinder_core::graph::{AREA_BUSY, AREA_PARK, AREA_VIBRANT};
    let g = fixture();
    let dir = std::env::temp_dir().join(format!("sidewinder-fixture-areas-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("areas.geojsonseq");
    // Tower Grove Park, roughly, and a row of cafés at Grand & Arsenal.
    let park = serde_json::json!({"type": "Feature", "properties": {"leisure": "park"}, "geometry": {"type": "Polygon",
        "coordinates": [[[-90.2665, 38.6045], [-90.2475, 38.6045], [-90.2475, 38.6095], [-90.2665, 38.6095], [-90.2665, 38.6045]]]}});
    let mut text = format!("{park}\n");
    for k in 0..10 {
        let cafe = serde_json::json!({"type": "Feature", "properties": {"amenity": "cafe"}, "geometry": {"type": "Point", "coordinates": [-90.2433, 38.6020 + k as f64 * 0.0002]}});
        text.push_str(&format!("{cafe}\n"));
    }
    std::fs::write(&path, text).unwrap();
    let areas = sidewinder_build::map_areas::Areas::read(&path).unwrap();
    let flags = sidewinder_build::map_areas::flags(g, &areas);
    assert_eq!(flags.len(), g.n_edges());
    let share = |f: u8| flags.iter().filter(|&&x| x & f != 0).count() as f64 / flags.len() as f64;
    assert!(share(AREA_PARK) > 0.05 && share(AREA_PARK) < 0.6, "parks {:.2}", share(AREA_PARK));
    assert!(share(AREA_VIBRANT) > 0.0 && share(AREA_VIBRANT) < 0.2, "vibrant {:.2}", share(AREA_VIBRANT));
    assert!(share(AREA_BUSY) > 0.02, "Grand and Arsenal, and their sidewalks: {:.2}", share(AREA_BUSY));
    // Grand itself is busy; a stretch of path deep in the park is in the park and not busy.
    let near = |p: [f64; 2]| {
        (0..g.n_edges())
            .min_by(|&a, &b| {
                let d = |e: usize| sidewinder_core::geo::haversine(g.coord(g.edge_from(e)), p);
                d(a).partial_cmp(&d(b)).unwrap()
            })
            .unwrap()
    };
    let in_park = near([-90.2560, 38.6070]);
    assert!(flags[in_park] & AREA_PARK != 0 && flags[in_park] & AREA_BUSY == 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn stored_car_facts_follow_spatial_way_order_and_round_trip() {
    use sidewinder_core::{car, graph};
    let g = fixture();
    assert_eq!(std::mem::size_of::<graph::WayInfo>(), 56);
    assert_eq!(std::mem::size_of::<car::CarWay>(), 4);
    assert_eq!(g.car_ways.len(), g.n_ways());
    assert_eq!(g.car_islands.len(), g.n_edges().div_ceil(32));
    assert!(g.car_ends.windows(2).all(|w| w[0][0] < w[1][0]));
    assert!(g.car_signs.windows(2).all(|w| w[0].way < w[1].way));
    assert!(g.car_exits.windows(2).all(|w| w[0].node < w[1].node));
    let raw = sidewinder_build::osm::read(&pbf()).unwrap();
    for (w, c) in g.ways_iter().zip(g.car_ways) {
        let tags = &raw.ways[raw.ways.binary_search_by_key(&w.osm_id, |w| w.id).unwrap()];
        if c.flags & car::CAR_FERRY == 0 {
            assert_eq!(*c, sidewinder_build::car::facts(tags).unwrap_or_default(), "way {}", w.osm_id);
        }
        assert!(c.fwd <= 150 && c.bwd <= 150);
    }
    let bytes = std::env::temp_dir().join(format!("car-facts-{}.swmap", std::process::id()));
    graph::save(g, &bytes).unwrap();
    let back = graph::load(&bytes).unwrap();
    assert_eq!(back.graph_id, g.graph_id);
    assert_eq!(back.car_ways, g.car_ways);
    assert_eq!(back.car_ends, g.car_ends);
    assert_eq!(back.car_islands, g.car_islands);
    let snap = sidewinder_core::snap::Snapper::new(&back);
    drop(snap);
    std::fs::remove_file(bytes).unwrap();
}

/// Deterministic generated sources/bounds on the Missouri PBF fixture: every
/// written state and all work counts are bit-identical to the existing tree.
#[test]
fn one_labelled_seed_equals_the_existing_tree() {
    use sidewinder_core::search::{Seed, SeedTree, Snap, Tree};
    let g = fixture();
    let mut rng = 127u64;
    for model in ["safer", "direct", "walk-direct", "walk-chill"] {
        let m = Metric::cached(g, Params::builtin(model, None).unwrap());
        let mut old = Tree::new(g);
        let mut new = SeedTree::new(g);
        for _ in 0..24 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let edge = ((rng >> 32) as usize % g.n_edges()) as u32;
            let frac = (rng % 1001) as f64 / 1000.0;
            let snap = Snap {
                edge,
                frac,
                point: g.coord(g.edge_from(edge as usize)),
                seg: 0,
                dist_m: 0.0,
                original: None,
                dir: None,
            };
            let seed = Seed {
                snap,
                cost: 0.0,
                seconds: 0.0,
                label: 127,
            };
            let bound = [0.0, 90.0, 900.0][(rng % 3) as usize];
            for backward in [false, true] {
                if backward {
                    old.backward_within(g, &m, &snap, bound, 1_000_000);
                    new.backward_seeds(g, &m, &[seed], bound, 1_000_000);
                } else {
                    old.forward_within(g, &m, &snap, bound, 1_000_000);
                    new.forward_seeds(g, &m, &[seed], bound, 1_000_000, None);
                }
                assert_eq!(old.result(), new.result());
                assert_eq!(old.settled, new.settled, "{model} {backward} {edge}");
                for target_edge in [edge, (edge + 1) % g.n_edges() as u32] {
                    let target = Snap {
                        edge: target_edge,
                        frac: 0.61,
                        point: g.coord(g.edge_from(target_edge as usize)),
                        ..snap
                    };
                    let a = if backward {
                        old.from_point(g, &m, &target)
                    } else {
                        old.to_point(g, &m, &target)
                    };
                    let b = if backward {
                        new.from_point(g, &m, &target)
                    } else {
                        new.to_point(g, &m, &target)
                    };
                    assert_eq!(a, b, "point {model} {backward} {edge} {target_edge}");
                }
                let a: Vec<_> = old.reached().collect();
                let b: Vec<_> = new.reached().collect();
                assert_eq!(a, b, "{model} {backward} {edge}");
                for (state, _) in b {
                    assert_eq!(new.label(state), Some(127));
                }
            }
        }
    }
}

/// The five profiles a region's hierarchy pool is built for.
const POOL: [&str; 5] = ["safer", "direct", "explore", "walk-direct", "car"];

fn key_hash_of(g: &sidewinder_core::graph::Graph, name: &str) -> String {
    sidewinder_core::hierarchy::weights::Profile::of(g, name, &Params::builtin(name, None).unwrap()).key_hash()
}

/// A weights file is named by its profile key's hash (`<graph>.hier.<16 hex>`)
/// and the key holds the parameters, not the built-in's name. A server finds
/// its files by these hashes, so a rename of a model or of a `Params` field
/// that moved one would leave every file unfound until a rebuild.
/// A built-in's new price moves its key on purpose: Explore's was
/// d9854e483b883208 before 1.0.1, 40d51848f3e19549 before its turns cost 6 s
/// and its busy riding 0.8 (1.5.0), and dc04117d28049c44 before 3.5.0 upgraded
/// Explore to graded street character (`vibrant`, `culture`, `waterfront`).
/// Split-turn (`turn_split: true`) and car `least_turn: true` (`car_knobs`)
/// move bike and car hashes to new keys while leaving walk hashes unchanged
/// and keeping legacy files loadable as lower bounds. 3.5.3 moved Safer's
/// key from 9c79cef3fcc7c584 to 606b763f1f4f471b (`wide_tertiary_factor: 0.54`)
/// while leaving every other model's key unchanged.
#[test]
fn the_pool_keys_are_the_recorded_ones() {
    let g = fixture();
    let got: Vec<String> = POOL.iter().map(|n| key_hash_of(g, n)).collect();
    assert_eq!(
        got,
        [
            "606b763f1f4f471b",
            "a6f5f72fe8caa2c5",
            "21b71dbde90ba0eb",
            "cb778f087f9122aa",
            "1395f4534b3cb8cb"
        ],
        "{got:?}"
    );
    // The key holds the parameters, not the name: the renamed model's is the same.
    let renamed: Vec<String> = ["safer", "direct", "explore", "walk-direct", "car"].iter().map(|n| key_hash_of(g, n)).collect();
    assert_eq!(renamed, got, "a model's new name moved its key");
}

/// The same hashes on the guard graph are the names of the weights files
/// beside it, and they load (skipped where `data/` isn't).
#[test]
fn the_guard_graphs_weights_files_still_load() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../data/graphs/missouri.swmap");
    if !path.exists() {
        eprintln!("skipped: no {}", path.display());
        return;
    }
    let g = sidewinder_core::graph::load(&path).unwrap();
    let hier = sidewinder_core::hierarchy::path_for(&path);
    let pool = sidewinder_core::hierarchy::Pool::load(&hier, &g).unwrap();
    assert!(pool.refused.is_empty(), "{:?}", pool.refused);
    let mut files: Vec<String> = pool.profiles.iter().map(|p| p.key_hash.clone()).collect();
    files.sort();
    let got: Vec<(String, String)> = POOL.iter().map(|n| (n.to_string(), key_hash_of(&g, n))).collect();
    let mut ours: Vec<String> = got.iter().map(|(_, h)| h.clone()).collect();
    ours.sort();
    assert_eq!(files, ours, "{got:?}");
    assert_eq!(
        got.iter().map(|(_, h)| h.as_str()).collect::<Vec<_>>(),
        [
            "0adbc2d80d88814e",
            "090b35689ca91245",
            "9e77b62bb0598dcd",
            "c3c7f87ed9f13dd1",
            "1c123db6c38ec038"
        ],
        "{got:?}"
    );
}
