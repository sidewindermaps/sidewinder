use super::*;
use sidewinder_core::graph::{
    self, CH_CULTURE, CH_FOOD, CH_INDIE, CH_NIGHTLIFE, CH_VIBRANT, CH_WATERFRONT, Graph, PathName, W_BRIDGE, W2_SIDEWALK, W3_ALLEY, save_character_for,
};
use sidewinder_core::kinds::{BUSY, QUIET, RoadClass};
use sidewinder_core::test_support::Network;
use std::sync::atomic::{AtomicUsize, Ordering};

const ORIGIN_LON: f64 = -90.2200;
const ORIGIN_LAT: f64 = 38.5950;

/// Converts local `(x_east_m, y_north_m)` offsets around `(ORIGIN_LON, ORIGIN_LAT)` to `[lon_1e7, lat_1e7]`.
fn pt_i32(x_m: f64, y_m: f64) -> [i32; 2] {
    let [lon, lat] = pt_deg(x_m, y_m);
    [(lon * 1e7).round() as i32, (lat * 1e7).round() as i32]
}

fn pt_deg(x_m: f64, y_m: f64) -> [f64; 2] {
    let kx = ORIGIN_LAT.to_radians().cos() * 111_320.0;
    let ky = 110_540.0;
    [ORIGIN_LON + x_m / kx, ORIGIN_LAT + y_m / ky]
}

/// Attaches a string table to a synthetic `test_support::Network` graph (id 0 = "").
fn set_strings(g: &mut Graph, strings: &[&str]) {
    let mut offsets = Vec::with_capacity(strings.len() + 1);
    let mut bytes = Vec::new();
    offsets.push(0u32);
    for s in strings {
        bytes.extend_from_slice(s.as_bytes());
        offsets.push(bytes.len() as u32);
    }
    g.str_offsets = Box::leak(offsets.into_boxed_slice());
    g.str_bytes = Box::leak(bytes.into_boxed_slice());
}

#[allow(clippy::too_many_arguments)]
fn make_point(x_m: f64, y_m: f64, street: Option<&str>, channel: usize, archetype: u8, weight: f32, tier: Tier, chain: bool) -> CharacterPoint {
    let [lng, lat] = pt_deg(x_m, y_m);
    let cap = if channel == CH_VIBRANT { f32::INFINITY } else { 4.0 };
    CharacterPoint {
        lng,
        lat,
        street: street.map(str::to_string),
        outline: None,
        channel: channel as u8,
        archetype,
        weight,
        cap,
        tier,
        chain,
        tod_weights: None,
    }
}

fn pulse_of(built: &BuiltCharacter, ch: usize, edge: u32) -> Option<BuiltEdgePulse> {
    built.per_channel_pulse[ch].iter().copied().find(|p| p.edge == edge)
}

#[test]
fn street_name_normalization_handles_directionals_suffixes_and_diacritics() {
    assert_eq!(normalize_street_name("Cherokee St"), "cherokee");
    assert_eq!(normalize_street_name("Cherokee Street"), "cherokee");
    assert_eq!(normalize_street_name("S. Grand Blvd."), "grand");
    assert_eq!(normalize_street_name("South Grand Boulevard"), "grand");
    assert_eq!(normalize_street_name("W. 4th St. N"), "4th");
    assert_eq!(normalize_street_name("Rue de Rivoli"), "de rivoli");
    assert_eq!(normalize_street_name("Via Condotti"), "condotti");
    assert_eq!(normalize_street_name("Friedrichstraße"), "friedrich");
    assert_eq!(normalize_street_name("Friedrichstrasse"), "friedrich");
    assert_eq!(normalize_street_name("Friedrichstr."), "friedrich");
    assert_eq!(normalize_street_name("Café Étoile Ave"), "cafe etoile");
    // Single remaining word is preserved.
    assert_eq!(normalize_street_name("North St"), "north");
    assert_eq!(normalize_street_name("St. Louis Ave"), "saint louis");
    assert_eq!(normalize_street_name("St. Charles Ave"), normalize_street_name("Saint Charles Avenue"));
    assert_eq!(normalize_street_name("Domstr."), "dom");
    assert_eq!(normalize_street_name("Domstraße"), "dom");
    assert_eq!(normalize_street_name("İstiklal Caddesi"), "istiklal caddesi");
    assert_eq!(normalize_street_name("Cafe\u{0301} E\u{0301}toile Ave"), "cafe etoile");
    assert_eq!(normalize_street_name("   "), "");
}

#[test]
fn parallel_back_alley_trap_zero_bleed() {
    // Nodes:
    // 0 (0, 0) --[Cherokee Street, e=0]--> 1 (100, 0)
    // 2 (0, -25) --[parallel alley, e=1]--> 3 (100, -25)
    // 0 (0, 0) --[connector side street, e=2]--> 2 (0, -25)
    // 4 (0, -90) --[Utah Street, e=3]--> 5 (100, -90)
    let mut net = Network::new(&[
        pt_i32(0.0, 0.0),
        pt_i32(100.0, 0.0),
        pt_i32(0.0, -25.0),
        pt_i32(100.0, -25.0),
        pt_i32(0.0, -90.0),
        pt_i32(100.0, -90.0),
    ]);
    let cherokee = net.edge(0, 1);
    cherokee.way.road_class = RoadClass::Secondary as u8;
    cherokee.way.name = 1;

    let alley = net.edge(2, 3);
    alley.way.road_class = RoadClass::Service as u8;
    alley.way.flags3 |= W3_ALLEY;

    let connector = net.edge(0, 2);
    connector.way.road_class = RoadClass::Residential as u8;
    connector.way.name = 2;

    let utah = net.edge(4, 5);
    utah.way.road_class = RoadClass::Residential as u8;
    utah.way.name = 3;

    let mut g = net.build();
    set_strings(&mut g, &["", "Cherokee Street", "Iowa Avenue", "Utah Street"]);

    let mut pts = Vec::new();
    // 6 venues with street="Cherokee St" placed at y=-16m (closer to the alley at -25m than Cherokee at 0m!)
    for i in 0..6 {
        let x = 15.0 + i as f64 * 12.0;
        pts.push(make_point(x, -16.0, Some("Cherokee St"), CH_VIBRANT, 0, 1.5, Tier::Supporting, false));
    }
    // 4 venues without street name placed at y=-12m (12m from Cherokee, 13m from alley) -> Tier 2 class bias picks Cherokee
    for i in 0..4 {
        let x = 20.0 + i as f64 * 18.0;
        pts.push(make_point(x, -12.0, None, CH_VIBRANT, 0, 1.5, Tier::Supporting, false));
    }

    let specs = default_builtin_specs();
    let built = build_character(&g, &specs, &pts, None).unwrap();

    let cherokee_pulse = pulse_of(&built, CH_VIBRANT, 0).expect("Cherokee Street should score");
    assert!(cherokee_pulse.routing_nibble >= 6, "Cherokee Street score too low: {cherokee_pulse:?}");
    assert!(
        pulse_of(&built, CH_VIBRANT, 1).is_none(),
        "parallel back alley must get zero bleed, got {:?}",
        pulse_of(&built, CH_VIBRANT, 1)
    );
    assert!(pulse_of(&built, CH_VIBRANT, 3).is_none(), "Utah Street 90m away must get 0");
    assert_eq!(built.stats.channels[CH_VIBRANT].points_street_matched, 6);
    assert_eq!(built.stats.channels[CH_VIBRANT].points_snapped, 10);
}

#[test]
fn dual_carriageway_splits_weight_fifty_fifty() {
    // Two parallel carriageways of "Grand Boulevard" separated by 14 m, no shared endpoints.
    let mut net = Network::new(&[pt_i32(0.0, 0.0), pt_i32(100.0, 0.0), pt_i32(0.0, 14.0), pt_i32(100.0, 14.0)]);
    for (a, b) in [(0, 1), (2, 3)] {
        let s = net.edge(a, b);
        s.way.road_class = RoadClass::Secondary as u8;
        s.way.name = 1;
    }
    let mut g = net.build();
    set_strings(&mut g, &["", "Grand Boulevard"]);

    let mut pts = Vec::new();
    for i in 0..10 {
        pts.push(make_point(
            10.0 + i as f64 * 8.0,
            -8.0,
            Some("S Grand Blvd"),
            CH_VIBRANT,
            0,
            3.0,
            Tier::Supporting,
            false,
        ));
    }
    let specs = default_builtin_specs();
    let built = build_character(&g, &specs, &pts, None).unwrap();

    let p0 = pulse_of(&built, CH_VIBRANT, 0).expect("carriageway 0 should score");
    let p1 = pulse_of(&built, CH_VIBRANT, 1).expect("carriageway 1 should score");
    assert_eq!(p0.routing_nibble, p1.routing_nibble, "dual carriageways should split 50/50");
    assert!(p0.routing_nibble >= 4, "dual carriageways should retain strong score: {p0:?}");
}

#[test]
fn highway_and_railway_barriers_block_bleed() {
    // Street A at y=-30 (same side as POIs at y=5 -> 35m away).
    // Barrier at y=15 (Motorway in case 1, railway in case 2).
    // Street B at y=22 (only 17m from POIs at y=5, but across the barrier at y=15!).
    let make_net = |with_motorway: bool| {
        let mut net = Network::new(&[
            pt_i32(0.0, -30.0),
            pt_i32(100.0, -30.0),
            pt_i32(0.0, 22.0),
            pt_i32(100.0, 22.0),
            pt_i32(-20.0, 15.0),
            pt_i32(120.0, 15.0),
        ]);
        net.edge(0, 1).way.name = 1; // edge 0: same side
        net.edge(2, 3).way.name = 2; // edge 1: across barrier
        if with_motorway {
            let m = net.edge(4, 5);
            m.way.road_class = RoadClass::Motorway as u8;
            m.way.flags = 0;
            m.way.foot = 0;
        }
        let mut g = net.build();
        set_strings(&mut g, &["", "Near Street", "Far Street"]);
        g
    };

    let mut pts = Vec::new();
    for i in 0..8 {
        pts.push(make_point(10.0 + i as f64 * 10.0, 5.0, None, CH_VIBRANT, 0, 2.0, Tier::Supporting, false));
    }
    let specs = default_builtin_specs();

    // Case 1: Motorway barrier blocks bleed across to Far Street (edge 1).
    let g_mw = make_net(true);
    let built_mw = build_character(&g_mw, &specs, &pts, None).unwrap();
    assert!(pulse_of(&built_mw, CH_VIBRANT, 0).is_some(), "Near Street on same side should score");
    assert!(
        pulse_of(&built_mw, CH_VIBRANT, 1).is_none(),
        "Far Street across motorway must NOT receive venues"
    );

    // Case 2: Railway barrier blocks bleed across to Far Street (edge 1).
    let g_rail = make_net(false);
    let mut water = WaterFeatures::default();
    water.add_rail_barrier(&[pt_deg(-20.0, 15.0), pt_deg(120.0, 15.0)]);
    let built_rail = build_character(&g_rail, &specs, &pts, Some(&water)).unwrap();
    assert!(pulse_of(&built_rail, CH_VIBRANT, 0).is_some(), "Near Street on same side should score");
    assert!(
        pulse_of(&built_rail, CH_VIBRANT, 1).is_none(),
        "Far Street across railway must NOT receive venues"
    );
}

#[test]
fn sidewalk_propagation_via_flag_and_path_name_beside() {
    // Edge 0: Cherokee Street (y=0, x=0..100)
    // Edge 1: Parallel W2_SIDEWALK (y=8, x=0..100), unnamed, no PathName
    // Edge 2: Parallel PathName::beside footway (y=-10, x=0..100), unnamed, no W2_SIDEWALK
    // Edge 3: Perpendicular W2_SIDEWALK footway (x=50, y=10..50), 90 deg angle
    let mut net = Network::new(&[
        pt_i32(0.0, 0.0),
        pt_i32(100.0, 0.0),
        pt_i32(0.0, 8.0),
        pt_i32(100.0, 8.0),
        pt_i32(0.0, -10.0),
        pt_i32(100.0, -10.0),
        pt_i32(50.0, 10.0),
        pt_i32(50.0, 50.0),
    ]);
    let main = net.edge(0, 1);
    main.way.road_class = RoadClass::Secondary as u8;
    main.way.name = 1;

    let sw1 = net.edge(2, 3);
    sw1.way.road_class = RoadClass::Footway as u8;
    sw1.way.flags2 |= W2_SIDEWALK;

    let sw2 = net.edge(4, 5);
    sw2.way.road_class = RoadClass::Footway as u8;

    let perp = net.edge(6, 7);
    perp.way.road_class = RoadClass::Footway as u8;
    perp.way.flags2 |= W2_SIDEWALK;

    let mut g = net.build();
    set_strings(&mut g, &["", "Cherokee Street"]);
    g.path_names = Box::leak(
        vec![PathName {
            edge: 2,
            beside: 1,
            beside_dm: 1000,
            crosses: 0,
        }]
        .into_boxed_slice(),
    );

    let mut pts = Vec::new();
    for i in 0..8 {
        pts.push(make_point(
            10.0 + i as f64 * 10.0,
            2.0,
            Some("Cherokee St"),
            CH_VIBRANT,
            0,
            2.0,
            Tier::Supporting,
            false,
        ));
    }
    let specs = default_builtin_specs();
    let built = build_character(&g, &specs, &pts, None).unwrap();

    let main_p = pulse_of(&built, CH_VIBRANT, 0).expect("main street should score");
    let sw1_p = pulse_of(&built, CH_VIBRANT, 1).expect("W2_SIDEWALK parallel edge should inherit score");
    let sw2_p = pulse_of(&built, CH_VIBRANT, 2).expect("PathName::beside edge should inherit score");
    assert_eq!(sw1_p.routing_nibble, main_p.routing_nibble);
    assert_eq!(sw2_p.routing_nibble, main_p.routing_nibble);
    assert!(
        pulse_of(&built, CH_VIBRANT, 3).is_none(),
        "perpendicular footway must NOT inherit parallel sidewalk score"
    );
}

#[test]
fn one_d_continuity_bridges_intersection_and_blocks_alley_turn() {
    // Cherokee Street:
    //   edge 0: (0,0) -> (80,0)  [populated]
    //   edge 1: (80,0) -> (100,0) [empty intersection bridge]
    //   edge 2: (100,0) -> (180,0) [populated]
    // Branching at node 1 (80,0):
    //   edge 3: W3_ALLEY (80,0) -> (80,-40) [must be blocked = 0]
    //   edge 4: side street (80,0) -> (80,160) [cross-street 1.6x => midpoint 0.5*1.6*160 = 128m > 120m => 0]
    let mut net = Network::new(&[
        pt_i32(0.0, 0.0),
        pt_i32(80.0, 0.0),
        pt_i32(100.0, 0.0),
        pt_i32(180.0, 0.0),
        pt_i32(80.0, -40.0),
        pt_i32(80.0, 160.0),
    ]);
    for (a, b) in [(0, 1), (1, 2), (2, 3)] {
        let s = net.edge(a, b);
        s.way.road_class = RoadClass::Secondary as u8;
        s.way.name = 1;
    }
    let alley = net.edge(1, 4);
    alley.way.road_class = RoadClass::Service as u8;
    alley.way.flags3 |= W3_ALLEY;

    let side = net.edge(1, 5);
    side.way.road_class = RoadClass::Residential as u8;
    side.way.name = 2;

    let mut g = net.build();
    set_strings(&mut g, &["", "Cherokee Street", "Side Street"]);

    let mut pts = Vec::new();
    // Venues on edge 0 and edge 2, NONE on edge 1.
    for i in 0..4 {
        pts.push(make_point(
            20.0 + i as f64 * 12.0,
            3.0,
            Some("Cherokee St"),
            CH_INDIE,
            i as u8,
            2.0,
            Tier::Hallmark,
            false,
        ));
        pts.push(make_point(
            120.0 + i as f64 * 12.0,
            3.0,
            Some("Cherokee St"),
            CH_INDIE,
            (i + 4) as u8,
            2.0,
            Tier::Hallmark,
            false,
        ));
    }

    let specs = default_builtin_specs();
    let built = build_character(&g, &specs, &pts, None).unwrap();

    assert!(pulse_of(&built, CH_INDIE, 0).is_some(), "block 1 should score");
    let bridge_p = pulse_of(&built, CH_INDIE, 1).expect("intersection block on same street should bridge smoothly");
    assert!(bridge_p.routing_nibble >= 6, "intersection bridge score too low: {bridge_p:?}");
    assert!(pulse_of(&built, CH_INDIE, 2).is_some(), "block 2 should score");
    assert!(pulse_of(&built, CH_INDIE, 3).is_none(), "alley turning off main street must get 0");
    assert!(
        pulse_of(&built, CH_INDIE, 4).is_none(),
        "long cross-street past 120m weighted radius must get 0"
    );
}

#[test]
fn waterfront_promenade_bridge_barrier_pond_and_continuity() {
    // Large river polygon: x in [0..300], y in [0..60] => 18,000 m² (>= 5,000 m²)
    // Linear river centerline along y = 30.
    // Edge 0: Footway promenade along south bank at y=-10, x=20..160 (140 m, <= 15m -> full proximity, promenade bonus 1.0)
    // Edge 1: Quiet street along south bank at y=-22, x=20..140 (120 m, 22m -> tapered proximity, quiet bonus 0.85)
    // Edge 2: Perpendicular road bridge crossing river (x=80, y=-15..75, W_BRIDGE, Secondary) -> MUST be 0
    // Edge 3: Perpendicular footbridge crossing river (x=110, y=-15..75, W_BRIDGE, Footway) -> MUST be 0
    // Edge 4: Street behind rail barrier on north bank (y=85, x=20..160, rail barrier at y=72) -> MUST be 0
    //
    // Tiny retention pond: x in [500..540], y in [0..40] => 1,600 m² (< 5,000 m²)
    // Edge 5: Footway beside tiny pond (x=500..540, y=-8, length 40m -> actually make 80m: x=480..560) -> MUST be 0
    //
    // Large lake: x in [800..920], y in [0..120] => 14,400 m² (>= 5,000 m²)
    // Edge 6: Short isolated footway stub (x=820..855, y=-8, length 35m < 60m continuity) -> MUST be 0
    let mut net = Network::new(&[
        pt_i32(20.0, -10.0),
        pt_i32(160.0, -10.0),
        pt_i32(20.0, -22.0),
        pt_i32(140.0, -22.0),
        pt_i32(80.0, -15.0),
        pt_i32(80.0, 75.0),
        pt_i32(110.0, -15.0),
        pt_i32(110.0, 75.0),
        pt_i32(20.0, 85.0),
        pt_i32(160.0, 85.0),
        pt_i32(480.0, -8.0),
        pt_i32(560.0, -8.0),
        pt_i32(820.0, -8.0),
        pt_i32(855.0, -8.0),
    ]);

    let prom = net.edge(0, 1);
    prom.way.road_class = RoadClass::Footway as u8;

    let quiet = net.edge(2, 3);
    quiet.way.road_class = RoadClass::Residential as u8;
    quiet.way.level = QUIET;

    let road_bridge = net.edge(4, 5);
    road_bridge.way.road_class = RoadClass::Secondary as u8;
    road_bridge.way.level = BUSY;
    road_bridge.way.flags |= W_BRIDGE;

    let foot_bridge = net.edge(6, 7);
    foot_bridge.way.road_class = RoadClass::Footway as u8;
    foot_bridge.way.flags |= W_BRIDGE;

    let behind_rail = net.edge(8, 9);
    behind_rail.way.road_class = RoadClass::Residential as u8;

    let pond_path = net.edge(10, 11);
    pond_path.way.road_class = RoadClass::Footway as u8;

    let stub_path = net.edge(12, 13);
    stub_path.way.road_class = RoadClass::Footway as u8;

    let g = net.build();

    let mut water = WaterFeatures::default();
    let river_poly = vec![pt_deg(0.0, 0.0), pt_deg(300.0, 0.0), pt_deg(300.0, 60.0), pt_deg(0.0, 60.0)];
    assert!(water.add_polygon(river_poly, vec![], 1.0, waterfront::MIN_WATER_AREA_M2));
    water.add_linear(&[pt_deg(0.0, 30.0), pt_deg(300.0, 30.0)], 1.0, true);
    // Rail barrier on north bank between river (y=60) and street (y=85).
    water.add_rail_barrier(&[pt_deg(0.0, 72.0), pt_deg(300.0, 72.0)]);

    // Tiny retention pond (< 5000 m²): rejected by add_polygon.
    let tiny_pond = vec![pt_deg(500.0, 0.0), pt_deg(540.0, 0.0), pt_deg(540.0, 40.0), pt_deg(500.0, 40.0)];
    assert!(!water.add_polygon(tiny_pond, vec![], 1.0, waterfront::MIN_WATER_AREA_M2));

    // Large lake next to 35m stub (< 60m continuity).
    let large_lake = vec![pt_deg(800.0, 0.0), pt_deg(920.0, 0.0), pt_deg(920.0, 120.0), pt_deg(800.0, 120.0)];
    assert!(water.add_polygon(large_lake, vec![], 1.0, waterfront::MIN_WATER_AREA_M2));

    let specs = default_builtin_specs();
    let built = build_character(&g, &specs, &[], Some(&water)).unwrap();

    let prom_p = pulse_of(&built, CH_WATERFRONT, 0).expect("river promenade should score");
    assert_eq!(prom_p.routing_nibble, 15, "close river promenade should score peak 15");
    assert_eq!(prom_p.intensity_step, 16);

    let quiet_p = pulse_of(&built, CH_WATERFRONT, 1).expect("quiet street 22m from bank should score");
    assert!(
        quiet_p.routing_nibble > 0 && quiet_p.routing_nibble < prom_p.routing_nibble,
        "quiet street further back should score strictly below promenade: {quiet_p:?}"
    );

    assert!(pulse_of(&built, CH_WATERFRONT, 2).is_none(), "perpendicular road bridge must score 0");
    assert!(pulse_of(&built, CH_WATERFRONT, 3).is_none(), "perpendicular footbridge must score 0");
    assert!(pulse_of(&built, CH_WATERFRONT, 4).is_none(), "street behind railway barrier must score 0");
    assert!(pulse_of(&built, CH_WATERFRONT, 5).is_none(), "tiny retention pond must score 0");
    assert!(pulse_of(&built, CH_WATERFRONT, 6).is_none(), "short <60m stub must fail continuity filter");
}

#[test]
fn small_town_local_standout_lifts_moderate_corridor() {
    // Build a network with one Main Street (edge 0: 100 m) plus 20 surrounding quiet
    // residential blocks within 1.5 km (total ~2 km of quiet streets).
    let mut nodes = vec![pt_i32(0.0, 0.0), pt_i32(100.0, 0.0)];
    for k in 0..20 {
        let y = 200.0 + k as f64 * 60.0;
        nodes.push(pt_i32(0.0, y));
        nodes.push(pt_i32(100.0, y));
    }
    let mut net = Network::new(&nodes);
    net.edge(0, 1).way.name = 1;
    for k in 0..20 {
        let a = 2 + k * 2;
        net.edge(a, a + 1).way.name = 2;
    }
    let mut g = net.build();
    set_strings(&mut g, &["", "Main Street", "Residential Street"]);

    let specs = default_builtin_specs();

    // Small town: moderate corridor ONLY on Main Street (total weight = 6.0 vs threshold 8.0 => r = 0.75).
    let mut small_town_pts = Vec::new();
    for i in 0..6 {
        small_town_pts.push(make_point(
            10.0 + i as f64 * 15.0,
            3.0,
            Some("Main St"),
            CH_VIBRANT,
            0,
            1.0,
            Tier::Supporting,
            false,
        ));
    }
    let small = build_character(&g, &specs, &small_town_pts, None).unwrap();
    let small_main = pulse_of(&small, CH_VIBRANT, 0).expect("small town Main Street should score");
    assert!(small_main.local_step >= 2, "small town Main Street should stand out locally: {small_main:?}");

    // Dense city: same 6.0 on Main Street, but all 20 surrounding blocks have 24.0 weight (r = 3.0).
    let mut dense_pts = small_town_pts;
    for k in 0..20 {
        let y = 200.0 + k as f64 * 60.0;
        for i in 0..12 {
            dense_pts.push(make_point(5.0 + i as f64 * 8.0, y + 3.0, None, CH_VIBRANT, 0, 2.0, Tier::Supporting, false));
        }
    }
    let dense = build_character(&g, &specs, &dense_pts, None).unwrap();
    let dense_main = pulse_of(&dense, CH_VIBRANT, 0).expect("dense city Main Street should score");
    assert!(
        small_main.local_step > dense_main.local_step,
        "small town local_step ({}) must exceed dense city ({})",
        small_main.local_step,
        dense_main.local_step
    );
    assert!(
        small_main.routing_nibble > dense_main.routing_nibble,
        "small town routing_nibble ({}) must exceed dense city ({})",
        small_main.routing_nibble,
        dense_main.routing_nibble
    );

    // Verify small-town routing rescue: a modest strip with r ~ 0.48 (intensity_step == 0,
    // local_step >= 2) stays out of `per_channel_pulse` (strictly intensity_step > 0)
    // while still getting a non-zero routing nibble in SWCHAR01!
    let mut modest_pts = Vec::new();
    for i in 0..3 {
        modest_pts.push(make_point(
            15.0 + i as f64 * 35.0,
            3.0,
            Some("Main St"),
            CH_VIBRANT,
            0,
            0.85,
            Tier::Supporting,
            false,
        ));
    }
    let modest = build_character(&g, &specs, &modest_pts, None).unwrap();
    assert!(
        modest.per_channel_pulse[CH_VIBRANT].iter().all(|p| p.intensity_step > 0),
        "pulse output must never contain intensity_step == 0"
    );
    assert!(
        modest.per_channel_pulse[CH_VIBRANT].is_empty(),
        "r < 0.55 strip should not emit a zero-intensity pulse feature"
    );
    assert_eq!(
        modest.stats.channels[CH_VIBRANT].active_edges, 1,
        "modest small-town Main Street should be rescued into SWCHAR01 routing"
    );
    assert_eq!(modest.active_bits[0] & 1, 1);
}

#[test]
fn custom_geojson_channel_import_and_swchar01_roundtrip() {
    assert!(parse_from_arg("murals.geojson:murals").is_ok());
    assert!(parse_from_arg("/tmp/a:b/murals.geojson:murals").is_ok());
    assert!(parse_from_arg("bad_no_colon").is_err());
    assert!(parse_from_arg("bad.geojson:parks").is_err(), "reserved name rejected");
    assert!(parse_from_arg("bad.geojson:lively").is_err(), "deprecated reserved name rejected");
    assert!(parse_from_arg("bad.geojson:trendy").is_err(), "retired reserved name rejected");

    let mut net = Network::new(&[pt_i32(0.0, 0.0), pt_i32(100.0, 0.0), pt_i32(0.0, 200.0), pt_i32(100.0, 200.0)]);
    net.edge(0, 1).way.name = 1;
    net.edge(2, 3).way.name = 2;
    let mut g = net.build();
    set_strings(&mut g, &["", "Art Alley Way", "Plain Street"]);

    let p1 = pt_deg(25.0, 4.0);
    let p2 = pt_deg(50.0, 4.0);
    let poly_sw = pt_deg(65.0, 2.0);
    let poly_se = pt_deg(85.0, 2.0);
    let poly_ne = pt_deg(85.0, 12.0);
    let poly_nw = pt_deg(65.0, 12.0);

    let geojson = serde_json::json!({
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [p1[0], p1[1]] },
                "properties": { "weight": 2.0, "street": "Art Alley Way", "archetype": "mural", "tier": "hallmark" }
            },
            {
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [p2[0], p2[1]] },
                "properties": { "weight": 2.0, "archetype": 1, "tier": "strong" }
            },
            {
                "type": "Feature",
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[
                        [poly_sw[0], poly_sw[1]],
                        [poly_se[0], poly_se[1]],
                        [poly_ne[0], poly_ne[1]],
                        [poly_nw[0], poly_nw[1]],
                        [poly_sw[0], poly_sw[1]]
                    ]]
                },
                "properties": { "weight": 3.0 }
            }
        ]
    })
    .to_string();

    let mut specs = default_builtin_specs();
    let murals_slot = specs.len() as u8;
    specs.push(custom_channel_spec("murals"));
    let pts = read_custom_geojson_str(&geojson, murals_slot).unwrap();
    assert_eq!(pts.len(), 3);
    assert!(pts[2].outline.is_some());

    let built = build_character(&g, &specs, &pts, None).unwrap();
    let mural_p = pulse_of(&built, murals_slot as usize, 0).expect("Art Alley Way should score in murals channel");
    assert!(mural_p.routing_nibble >= 8);
    assert!(pulse_of(&built, murals_slot as usize, 1).is_none());

    // Round-trip through SWCHAR01 and load onto Graph.
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("sw-custom-char-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("test.swmap.char");
    let meta = serde_json::json!({"source": "custom"});
    save_character_for(&out, g.graph_id, built.payload(&meta)).unwrap();

    g.try_load_character(&out).unwrap();
    assert!(g.has_character());
    assert_eq!(g.char_channel_slot("murals"), Some(6));
    assert_eq!(g.char_raw_nibble(0, 6), mural_p.routing_nibble);
    assert_eq!(g.char_raw_nibble(1, 6), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn osm_pbf_end_to_end_extract_build_and_determinism() {
    use sidewinder_osm::test_support as osm_ts;

    let mut pbf = osm_ts::Pbf::default();
    let mut next_node = 1i64;
    let mut add_node = |pbf: &mut osm_ts::Pbf, x_m: f64, y_m: f64, tags: &[(&str, &str)]| -> i64 {
        let id = next_node;
        next_node += 1;
        let [lon, lat] = pt_deg(x_m, y_m);
        pbf.node(id, lon, lat, tags);
        id
    };

    // Main commercial street: y=0, x=0..120
    let n0 = add_node(&mut pbf, 0.0, 0.0, &[]);
    let n1 = add_node(&mut pbf, 120.0, 0.0, &[]);
    // Riverfront footway: y=200, x=0..140
    let n2 = add_node(&mut pbf, 0.0, 200.0, &[]);
    let n3 = add_node(&mut pbf, 140.0, 200.0, &[]);
    // Connect the two streets at x=0
    // Water polygon north of footway: x=0..180, y=210..270 (10,800 m²)
    let w0 = add_node(&mut pbf, 0.0, 210.0, &[]);
    let w1 = add_node(&mut pbf, 180.0, 210.0, &[]);
    let w2 = add_node(&mut pbf, 180.0, 270.0, &[]);
    let w3 = add_node(&mut pbf, 0.0, 270.0, &[]);

    // Urban POIs along Main Street (non-chain indie, nightlife, food, culture)
    for i in 0..3 {
        let x = 20.0 + i as f64 * 25.0;
        add_node(&mut pbf, x, 4.0, &[("shop", "books"), ("addr:street", "Main Street")]);
        add_node(&mut pbf, x + 3.0, 4.0, &[("shop", "music"), ("addr:street", "Main Street")]);
        add_node(&mut pbf, x + 6.0, 4.0, &[("amenity", "bar"), ("addr:street", "Main Street")]);
        add_node(&mut pbf, x + 7.5, 4.0, &[("amenity", "nightclub"), ("addr:street", "Main Street")]);
        add_node(
            &mut pbf,
            x + 9.0,
            4.0,
            &[("amenity", "restaurant"), ("cuisine", "mexican"), ("addr:street", "Main Street")],
        );
        add_node(&mut pbf, x + 12.0, 4.0, &[("amenity", "cafe"), ("addr:street", "Main Street")]);
        add_node(&mut pbf, x + 15.0, 4.0, &[("tourism", "museum"), ("addr:street", "Main Street")]);
    }

    pbf.way(1, &[n0, n1], &[("highway", "secondary"), ("name", "Main Street")]);
    pbf.way(2, &[n2, n3], &[("highway", "footway")]);
    pbf.way(3, &[n0, n2], &[("highway", "residential"), ("name", "Connector Street")]);
    pbf.way(4, &[w0, w1, w2, w3, w0], &[("natural", "water")]);

    let file = osm_ts::File::new(&pbf.blocks());
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("sw-osm-char-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let map_path = dir.join("town.swmap");
    let ex = crate::osm::Extract::read(&file.0, &dir).unwrap();
    let (built_graph, _) = crate::build(ex, None).unwrap();
    graph::save(&built_graph, &map_path).unwrap();

    let extract = extract_from_pbf(&file.0, true, true).unwrap();
    assert!(extract.poi_nodes >= 18);
    assert_eq!(extract.water_polygons, 1);

    let g = graph::load(&map_path).unwrap();
    let specs = default_builtin_specs();
    let built1 = build_character(&g, &specs, &extract.urban_points, Some(&extract.water)).unwrap();
    let built2 = build_character(&g, &specs, &extract.urban_points, Some(&extract.water)).unwrap();

    assert_eq!(built1.active_bits, built2.active_bits);
    assert_eq!(built1.rank_dir, built2.rank_dir);
    assert_eq!(built1.values, built2.values);
    assert_eq!(built1.per_channel_pulse, built2.per_channel_pulse);

    let meta = serde_json::json!({"source": "osm"});
    graph::save_character(&map_path, built1.payload(&meta)).unwrap();

    // Reload graph and verify automatic `.char` sidecar attachment!
    let g_loaded = graph::load(&map_path).unwrap();
    assert!(g_loaded.has_character());

    let main_edge = (0..g_loaded.n_edges())
        .find(|&e| g_loaded.name(g_loaded.way_cold_of((e * 2) as u32).name) == "Main Street")
        .expect("Main Street edge");
    let footway_edge = (0..g_loaded.n_edges())
        .find(|&e| g_loaded.way_hot_of((e * 2) as u32).rc() == RoadClass::Footway)
        .expect("riverfront footway edge");

    assert!(g_loaded.char_builtin_score(main_edge, CH_VIBRANT) > 0.3);
    assert!(g_loaded.char_builtin_score(main_edge, CH_INDIE) > 0.3);
    assert!(g_loaded.char_builtin_score(main_edge, CH_NIGHTLIFE) > 0.3);
    assert!(g_loaded.char_builtin_score(main_edge, CH_FOOD) > 0.2);
    assert!(g_loaded.char_builtin_score(main_edge, CH_CULTURE) > 0.2);
    assert_eq!(g_loaded.char_builtin_score(main_edge, CH_WATERFRONT), 0.0);
    assert!(
        g_loaded.char_builtin_score(footway_edge, CH_WATERFRONT) > 0.8,
        "riverfront footway should score high waterfront"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn chain_and_diversity_gates_reject_strip_malls_and_monocultures() {
    let mut net = Network::new(&[pt_i32(0.0, 0.0), pt_i32(100.0, 0.0), pt_i32(0.0, 200.0), pt_i32(100.0, 200.0)]);
    net.edge(0, 1).way.name = 1; // Strip Mall Road
    net.edge(2, 3).way.name = 2; // Diverse Food Row
    let mut g = net.build();
    set_strings(&mut g, &["", "Strip Mall Road", "Diverse Food Row"]);

    let mut pts = Vec::new();
    // 10 chain stores on Strip Mall Road: fails vibrant min_non_chain=2.0 and indie max_chain=0.0.
    for i in 0..10 {
        let x = 5.0 + i as f64 * 9.0;
        pts.push(make_point(x, 3.0, Some("Strip Mall Rd"), CH_VIBRANT, 0, 0.35, Tier::Supporting, true));
        pts.push(make_point(x, 3.0, Some("Strip Mall Rd"), CH_INDIE, 0, 2.0, Tier::Hallmark, true));
        // 5 identical-archetype non-chain restaurants on Strip Mall Road: fails food min_archetypes=2.
        if i < 5 {
            pts.push(make_point(x, 3.0, Some("Strip Mall Rd"), CH_FOOD, 0, 1.5, Tier::Hallmark, false));
        }
    }
    // Diverse Food Row: 3 restaurants (arch 0) + 3 cafes (arch 1) => passes food diversity gate.
    for i in 0..3 {
        let x = 15.0 + i as f64 * 25.0;
        pts.push(make_point(x, 203.0, Some("Diverse Food Row"), CH_FOOD, 0, 1.5, Tier::Hallmark, false));
        pts.push(make_point(x + 8.0, 203.0, Some("Diverse Food Row"), CH_FOOD, 1, 1.25, Tier::Strong, false));
    }

    let specs = default_builtin_specs();
    let built = build_character(&g, &specs, &pts, None).unwrap();

    assert!(
        pulse_of(&built, CH_VIBRANT, 0).is_none(),
        "pure chain strip mall must fail vibrant non-chain gate"
    );
    assert!(pulse_of(&built, CH_INDIE, 0).is_none(), "chains must fail indie gate");
    assert!(pulse_of(&built, CH_FOOD, 0).is_none(), "single-archetype cluster must fail food diversity gate");
    assert!(pulse_of(&built, CH_FOOD, 1).is_some(), "multi-archetype food row must pass food diversity gate");
}

#[test]
fn outline_polygon_snaps_large_building_whose_centroid_exceeds_point_radius() {
    let mut net = Network::new(&[pt_i32(0.0, 0.0), pt_i32(120.0, 0.0)]);
    net.edge(0, 1).way.name = 1;
    let mut g = net.build();
    set_strings(&mut g, &["", "Museum Way"]);

    // Building footprint spans y in [10..110], so its centroid is at y=60m (> 45m point snap radius!),
    // while its front wall is only 10m from Museum Way (<= 25m outline snap radius!).
    let outline = vec![vec![pt_deg(20.0, 10.0), pt_deg(100.0, 10.0), pt_deg(100.0, 110.0), pt_deg(20.0, 110.0)]];
    let center = pt_deg(60.0, 60.0);
    let mut pts = Vec::new();
    for i in 0..3 {
        pts.push(CharacterPoint {
            lng: center[0],
            lat: center[1],
            street: None,
            outline: Some(outline.clone()),
            channel: CH_CULTURE as u8,
            archetype: i,
            weight: 2.0,
            cap: 3.0,
            tier: Tier::Hallmark,
            chain: false,
            tod_weights: None,
        });
    }
    let specs = default_builtin_specs();
    let built = build_character(&g, &specs, &pts, None).unwrap();
    assert_eq!(built.stats.channels[CH_CULTURE].points_snapped, 3);
    assert!(pulse_of(&built, CH_CULTURE, 0).is_some(), "outline boundary within 25m must snap to Museum Way");
}

#[test]
fn chain_does_not_satisfy_food_diversity_gate() {
    let mut net = Network::new(&[pt_i32(0.0, 0.0), pt_i32(100.0, 0.0)]);
    net.edge(0, 1).way.name = 1;
    let mut g = net.build();
    set_strings(&mut g, &["", "Mono Street"]);

    // 4 non-chain restaurants (arch 0) + 4 chain cafes (arch 1): chains must NOT
    // set archetype_mask, so food's min_archetypes=2 diversity gate must fail!
    let mut pts = Vec::new();
    for i in 0..4 {
        let x = 10.0 + i as f64 * 20.0;
        pts.push(make_point(x, 3.0, Some("Mono St"), CH_FOOD, 0, 1.5, Tier::Hallmark, false));
        pts.push(make_point(x + 5.0, 3.0, Some("Mono St"), CH_FOOD, 1, 0.35, Tier::Strong, true));
    }
    let specs = default_builtin_specs();
    let built = build_character(&g, &specs, &pts, None).unwrap();
    assert!(
        pulse_of(&built, CH_FOOD, 0).is_none(),
        "chain venues must not satisfy non-chain archetype diversity gate"
    );
}

#[test]
fn long_edge_density_normalization_and_adjacent_long_edges_exchange() {
    // Edge 0: 1,000 m arterial with 10 shops scattered evenly 1 every 100 m -> low true density.
    // Edge 1 + Edge 2: two adjacent 250 m edges sharing node (250, 500) with indie venues
    // 20 m on each side of the shared intersection -> must smoothly exchange across the junction!
    let mut net = Network::new(&[
        pt_i32(0.0, 0.0),
        pt_i32(1000.0, 0.0),
        pt_i32(0.0, 500.0),
        pt_i32(250.0, 500.0),
        pt_i32(500.0, 500.0),
    ]);
    net.edge(0, 1).way.name = 1; // 1 km arterial
    net.edge(2, 3).way.name = 2; // 250 m block A
    net.edge(3, 4).way.name = 2; // 250 m block B
    let mut g = net.build();
    set_strings(&mut g, &["", "Long Arterial", "Twin Corridor"]);

    let mut pts = Vec::new();
    // 10 scattered shops along 1,000 m arterial (1 every 100 m, weight 1.0 each).
    for i in 0..10 {
        pts.push(make_point(
            50.0 + i as f64 * 100.0,
            3.0,
            Some("Long Arterial"),
            CH_VIBRANT,
            0,
            1.0,
            Tier::Supporting,
            false,
        ));
    }
    // Two adjacent 250 m blocks sharing x=250: place venues 20 m on each side of the
    // shared junction such that each side alone has hallmark=1.5 (< indie min_hallmark=2.0),
    // plus strong companions so once the two sides exchange weight across the junction
    // (50 m sub-segment spacing, k=0.583) both edges pass the hallmark gate (1.0) and activate.
    pts.push(make_point(230.0, 503.0, Some("Twin Corridor"), CH_INDIE, 0, 0.75, Tier::Hallmark, false));
    for a in 1..=5u8 {
        pts.push(make_point(232.0, 503.0, Some("Twin Corridor"), CH_INDIE, a, 2.0, Tier::Strong, false));
    }
    pts.push(make_point(270.0, 503.0, Some("Twin Corridor"), CH_INDIE, 6, 0.75, Tier::Hallmark, false));
    for a in 7..=11u8 {
        pts.push(make_point(268.0, 503.0, Some("Twin Corridor"), CH_INDIE, a, 2.0, Tier::Strong, false));
    }

    let specs = default_builtin_specs();
    let built = build_character(&g, &specs, &pts, None).unwrap();

    // 1 km arterial with 1 shop/100m sees ~1.1 weight per 50m subsegment (< min_non_chain=1.2) -> 0!
    assert!(
        pulse_of(&built, CH_VIBRANT, 0).is_none(),
        "1 km arterial with sparse scattered shops must not inflate into a vibrant strip: {:?}",
        pulse_of(&built, CH_VIBRANT, 0)
    );
    // Both 250 m edges exchanged weight across their shared junction (hallmark = 0.75 + 0.583*0.75 = 1.19 >= 1.0).
    assert_eq!(
        built.stats.channels[CH_INDIE].active_edges, 2,
        "adjacent 250 m edges with venues 20 m across their junction must both activate via sub-segment exchange"
    );

    // Negative control: disconnect the two 250 m edges (no shared node) -> neither passes min_hallmark=1.0 alone!
    let mut net_split = Network::new(&[pt_i32(0.0, 500.0), pt_i32(250.0, 500.0), pt_i32(250.0, 500.0), pt_i32(500.0, 500.0)]);
    net_split.edge(0, 1).way.name = 1;
    net_split.edge(2, 3).way.name = 1;
    let mut g_split = net_split.build();
    set_strings(&mut g_split, &["", "Twin Corridor"]);
    let indie_pts: Vec<CharacterPoint> = pts.into_iter().filter(|p| p.channel == CH_INDIE as u8).collect();
    let built_split = build_character(&g_split, &specs, &indie_pts, None).unwrap();
    assert_eq!(
        built_split.stats.channels[CH_INDIE].active_edges, 0,
        "disconnected 250 m edges with 0.75 hallmark each must not pass indie min_hallmark=1.0"
    );
}

#[test]
fn corridor_platform_tram_underground_culvert_and_cantilevered_boardwalk() {
    use sidewinder_osm::test_support as osm_ts;

    // 1. RoadClass::Corridor and RoadClass::Platform are excluded from is_character_edge.
    let mut net = Network::new(&[pt_i32(0.0, 0.0), pt_i32(100.0, 0.0), pt_i32(0.0, 20.0), pt_i32(100.0, 20.0)]);
    net.edge(0, 1).way.road_class = RoadClass::Corridor as u8;
    net.edge(2, 3).way.road_class = RoadClass::Platform as u8;
    let g_excl = net.build();
    assert!(!is_character_edge(&g_excl, 0));
    assert!(!is_character_edge(&g_excl, 1));

    // 2. OSM PBF checks:
    //    - railway=tram and underground subway (layer=-1 / location=underground) are NOT barriers
    //    - tunnel=culvert river is excluded from waterfront
    //    - amenity=parking / bench / leisure=pitch / tourism=information emit zero urban POIs
    let mut pbf = osm_ts::Pbf::default();
    let mut nid = 1i64;
    let mut add = |pbf: &mut osm_ts::Pbf, x: f64, y: f64, tags: &[(&str, &str)]| -> i64 {
        let id = nid;
        nid += 1;
        let [lon, lat] = pt_deg(x, y);
        pbf.node(id, lon, lat, tags);
        id
    };
    let t0 = add(&mut pbf, 0.0, 10.0, &[]);
    let t1 = add(&mut pbf, 100.0, 10.0, &[]);
    let s0 = add(&mut pbf, 0.0, 12.0, &[]);
    let s1 = add(&mut pbf, 100.0, 12.0, &[]);
    let c0 = add(&mut pbf, 0.0, 0.0, &[]);
    let c1 = add(&mut pbf, 150.0, 0.0, &[]);
    let r0 = add(&mut pbf, 0.0, 50.0, &[]);
    let r1 = add(&mut pbf, 100.0, 50.0, &[]);
    // Non-urban noise nodes must produce 0 POIs.
    add(&mut pbf, 20.0, 5.0, &[("amenity", "parking")]);
    add(&mut pbf, 25.0, 5.0, &[("amenity", "bench")]);
    add(&mut pbf, 30.0, 5.0, &[("leisure", "pitch")]);
    add(&mut pbf, 35.0, 5.0, &[("tourism", "information")]);

    pbf.way(1, &[t0, t1], &[("railway", "tram")]);
    pbf.way(2, &[s0, s1], &[("railway", "subway"), ("layer", "-1")]);
    pbf.way(3, &[s0, s1], &[("railway", "light_rail"), ("location", "underground")]);
    pbf.way(4, &[c0, c1], &[("waterway", "river"), ("tunnel", "culvert")]);
    pbf.way(5, &[r0, r1], &[("railway", "rail")]); // surface rail IS a barrier

    let file = osm_ts::File::new(&pbf.blocks());
    let extract = extract_from_pbf(&file.0, true, true).unwrap();
    assert_eq!(extract.urban_points.len(), 0, "parking/bench/pitch/information must produce 0 POIs");
    assert_eq!(extract.poi_nodes, 0);
    assert_eq!(extract.water_lines, 0, "culverted river must be excluded");
    assert_eq!(extract.rail_ways, 1, "only surface heavy/light rail is a barrier (not tram or underground)");

    // 3. Cantilevered boardwalk (W_BRIDGE, Footway) running parallel 4m inside a river polygon
    //    scores waterfront, while a perpendicular footbridge crossing across the river scores 0.
    let mut net2 = Network::new(&[pt_i32(20.0, 4.0), pt_i32(160.0, 4.0), pt_i32(90.0, -10.0), pt_i32(90.0, 70.0)]);
    let boardwalk = net2.edge(0, 1);
    boardwalk.way.road_class = RoadClass::Footway as u8;
    boardwalk.way.flags |= W_BRIDGE;
    let cross_bridge = net2.edge(2, 3);
    cross_bridge.way.road_class = RoadClass::Footway as u8;
    cross_bridge.way.flags |= W_BRIDGE;
    let g_bw = net2.build();

    let mut water = WaterFeatures::default();
    let river_poly = vec![pt_deg(0.0, 0.0), pt_deg(200.0, 0.0), pt_deg(200.0, 60.0), pt_deg(0.0, 60.0)];
    assert!(water.add_polygon(river_poly, vec![], 1.0, waterfront::MIN_WATER_AREA_M2));
    let built_bw = build_character(&g_bw, &default_builtin_specs(), &[], Some(&water)).unwrap();
    assert!(
        pulse_of(&built_bw, CH_WATERFRONT, 0).is_some(),
        "cantilevered parallel boardwalk <= 12m inside bank must score waterfront"
    );
    assert!(
        pulse_of(&built_bw, CH_WATERFRONT, 1).is_none(),
        "perpendicular footbridge crossing river interior must score 0"
    );
}

#[test]
fn antimeridian_edge_mid_barriers_and_waterfront() {
    // Place a 120 m promenade straddling +/-180 deg longitude at latitude 0.
    let a = [1_799_995_000i32, 0]; // 179.9995 E
    let b = [-1_799_995_000i32, 0]; // 179.9995 W (~111 m across the date line)
    let mut net = Network::new(&[a, b]);
    net.edge(0, 1).way.road_class = RoadClass::Footway as u8;
    let g = net.build();

    let mid = smooth::edge_mid(&g, 0);
    assert!(mid[0].abs() > 179.9, "antimeridian edge_mid must stay near +/-180, not wrap to 0: {mid:?}");

    // Coastline running 10 m north of the promenade across the date line.
    let mut water = WaterFeatures::default();
    water.add_linear(&[[179.9990, 0.0001], [-179.9990, 0.0001]], 1.0, false);
    let barriers = BarrierIndex::build(&g, &[]);
    let wf = score_waterfront(&g, &water, &barriers);
    assert_eq!(wf.len(), 1, "antimeridian waterfront promenade must score");
    assert!(wf[0].routing_nibble >= 12);

    // Rail barrier sitting between promenade (lat 0.0) and coastline (lat 0.0001) across +/-180 blocks it!
    water.add_rail_barrier(&[[179.9990, 0.00005], [-179.9990, 0.00005]]);
    let barriers_rail = BarrierIndex::build(&g, &water.rail_barriers);
    assert!(barriers_rail.segment_crosses_barrier([179.9998, 0.0], [-179.9998, 0.0001]));
    let wf_blocked = score_waterfront(&g, &water, &barriers_rail);
    assert!(wf_blocked.is_empty(), "antimeridian rail barrier must block waterfront");
}

#[test]
fn custom_geojson_edge_cases_and_late_night_hours() {
    // f64 -> f32 overflow (1e300) and underflow (1e-50) rejected cleanly.
    let make_fc = |props: serde_json::Value| {
        serde_json::json!({
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [-90.22, 38.59] },
                "properties": props
            }]
        })
        .to_string()
    };
    assert!(read_custom_geojson_str(&make_fc(serde_json::json!({"weight": 1e300})), 0).is_err());
    assert!(read_custom_geojson_str(&make_fc(serde_json::json!({"weight": 1e-50})), 0).is_err());
    assert!(read_custom_geojson_str(&make_fc(serde_json::json!({"cap": 1e300})), 0).is_err());
    assert!(read_custom_geojson_str(&make_fc(serde_json::json!({"cap": 1e-50})), 0).is_err());
    // Out-of-range coordinates rejected.
    let bad_coord = serde_json::json!({
        "type": "FeatureCollection",
        "features": [{"type": "Feature", "geometry": {"type": "Point", "coordinates": [181.0, 0.0]}, "properties": {}}]
    })
    .to_string();
    assert!(read_custom_geojson_str(&bad_coord, 0).is_err());

    // Shared per-channel archetype map reserves 0 for untyped, assigns 1..=63, and errors on 64th!
    let mut shared = std::collections::HashMap::new();
    let f1 = read_custom_geojson_str_with_archetypes(&make_fc(serde_json::json!({})), 0, &mut shared).unwrap();
    assert_eq!(f1[0].archetype, 0);
    let f2 = read_custom_geojson_str_with_archetypes(&make_fc(serde_json::json!({"archetype": "mural"})), 0, &mut shared).unwrap();
    assert_eq!(f2[0].archetype, 1);
    let f3 = read_custom_geojson_str_with_archetypes(&make_fc(serde_json::json!({"archetype": "MURAL"})), 0, &mut shared).unwrap();
    assert_eq!(f3[0].archetype, 1, "same archetype across files reuses shared ID");
    for k in 2..=63 {
        let res = read_custom_geojson_str_with_archetypes(&make_fc(serde_json::json!({"archetype": format!("kind_{k}")})), 0, &mut shared).unwrap();
        assert_eq!(res[0].archetype, k as u8);
    }
    assert!(
        read_custom_geojson_str_with_archetypes(&make_fc(serde_json::json!({"archetype": "overflow_64"})), 0, &mut shared).is_err(),
        "64th distinct string archetype must error"
    );

    // Late-night opening_hours parsing with spaces and off/closed rules.
    assert!(is_late_night_hours("24/7"));
    assert!(is_late_night_hours("Mo-Su 11:00 - 23:30"));
    assert!(is_late_night_hours("Fr-Sa 18:00 - 02:00"));
    assert!(!is_late_night_hours("Mo-Fr 11:00-21:00; Sa-Su off"));
    assert!(!is_late_night_hours("23:00-02:00 closed"));
    assert!(!is_late_night_hours("Mo-Su 09:00-22:00"));
}

#[test]
fn parse_opening_hours_tod_handles_overnight_split_weekday_and_fallback() {
    assert_eq!(parse_opening_hours_tod("24/7"), Some([1.0, 1.0, 1.0, 1.0]));
    // Cafe open 07:00-15:00 daily: active at 08:30 & 14:00, closed at 19:30 & 23:30.
    assert_eq!(parse_opening_hours_tod("07:00-15:00"), Some([1.0, 1.0, 0.0, 0.0]));
    // Late bar open 18:00-02:00 daily: closed at 08:30 & 14:00, open at 19:30 & 23:30.
    assert_eq!(parse_opening_hours_tod("18:00-02:00"), Some([0.0, 0.0, 1.0, 1.0]));
    // Extended OSM hours `17:00-26:00` equivalent to `17:00-02:00`.
    assert_eq!(parse_opening_hours_tod("17:00-26:00"), Some([0.0, 0.0, 1.0, 1.0]));
    // Weekday-only lunch/dinner split + Sunday closed.
    let split = parse_opening_hours_tod("Mo-Sa 11:00-14:30, 17:30-22:00; Su off").unwrap();
    assert_eq!(split[0], 0.0);
    assert!((split[1] - 6.0 / 7.0).abs() < 1e-6);
    assert!((split[2] - 6.0 / 7.0).abs() < 1e-6);
    assert_eq!(split[3], 0.0);
    // Weekend late bar only.
    let wknd = parse_opening_hours_tod("Fr-Sa 20:00-03:00").unwrap();
    assert_eq!(wknd[0], 0.0);
    assert_eq!(wknd[1], 0.0);
    assert_eq!(wknd[2], 0.0);
    assert!((wknd[3] - 2.0 / 7.0).abs() < 1e-6);
    // Unparseable returns None so callers use category fallback.
    assert_eq!(parse_opening_hours_tod("by appointment"), None);
    assert_eq!(parse_opening_hours_tod("sunrise-sunset"), None);
    assert_eq!(parse_opening_hours_tod(""), None);

    // Late-night probes cover BOTH 23:30 and 00:30 without double counting.
    assert_eq!(parse_opening_hours_tod("22:00-02:00"), Some([0.0, 0.0, 0.0, 1.0]));
    assert_eq!(parse_opening_hours_tod("23:45-04:00"), Some([0.0, 0.0, 0.0, 1.0]));
    assert_eq!(parse_opening_hours_tod("00:00-06:00"), Some([0.0, 0.0, 0.0, 1.0]));
    let fri_late = parse_opening_hours_tod("Fr 23:45-04:00").unwrap();
    assert!((fri_late[3] - 1.0 / 7.0).abs() < 1e-6, "fri_late={fri_late:?}");

    // Multi-token comma-separated weekday closing rule (`Sa, Su off`).
    let wkdays = parse_opening_hours_tod("Mo-Su 08:00-22:00; Sa, Su off").unwrap();
    assert!((wkdays[0] - 5.0 / 7.0).abs() < 1e-6, "wkdays={wkdays:?}");
    assert!((wkdays[1] - 5.0 / 7.0).abs() < 1e-6);
    assert!((wkdays[2] - 5.0 / 7.0).abs() < 1e-6);
    assert_eq!(wkdays[3], 0.0);

    // Quoted comments containing `"closed"`/`"off"` do not cancel open hours, and Unicode dashes normalize.
    assert_eq!(
        parse_opening_hours_tod("Mo\u{2013}Su 08:00\u{2014}22:00 \"closed on snow days\""),
        Some([1.0, 1.0, 1.0, 0.0])
    );

    // Custom GeoJSON `todWeights` validation (MEDIUM-1): reject malformed values, fall back only on absent/null.
    let make_fc = |props: serde_json::Value| -> String {
        serde_json::json!({
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "geometry": {"type": "Point", "coordinates": [-90.25, 38.61]},
                "properties": props
            }]
        })
        .to_string()
    };
    let mut shared = HashMap::new();
    let ok_w = read_custom_geojson_str_with_archetypes(&make_fc(serde_json::json!({"todWeights": [0.1, 0.5, 0.9, 1.0]})), 0, &mut shared).unwrap();
    assert_eq!(ok_w[0].tod_weights, Some([0.1, 0.5, 0.9, 1.0]));
    let null_fallback = read_custom_geojson_str_with_archetypes(
        &make_fc(serde_json::json!({"todWeights": null, "opening_hours": "07:00-15:00"})),
        0,
        &mut shared,
    )
    .unwrap();
    assert_eq!(null_fallback[0].tod_weights, Some([1.0, 1.0, 0.0, 0.0]));
    for bad_props in [
        serde_json::json!({"todWeights": "morning"}),
        serde_json::json!({"todWeights": [0.5, 0.5, 0.5]}),
        serde_json::json!({"todWeights": [0.5, 0.5, 0.5, 1.5]}),
        serde_json::json!({"todWeights": [-0.1, 0.5, 0.5, 0.5]}),
        serde_json::json!({"todWeights": [0.5, "bad", 0.5, 0.5]}),
    ] {
        assert!(
            read_custom_geojson_str_with_archetypes(&make_fc(bad_props.clone()), 0, &mut shared).is_err(),
            "invalid todWeights must error: {bad_props}"
        );
    }
}

#[test]
fn builder_smooths_tod_periods_propagates_to_sidewalks_and_excludes_waterfront() {
    // Edge 0: Morning Cafe St (0..100m, y=0)
    // Edge 1: Parallel sidewalk beside Morning Cafe St (0..100m, y=8m)
    // Edge 2: Late Bar St (0..100m, y=300m, isolated from Cafe St)
    // Edge 3: Waterfront promenade (0..100m, y=600m, water shoreline at y=608m)
    let mut net = Network::new(&[
        pt_i32(0.0, 0.0),
        pt_i32(100.0, 0.0),
        pt_i32(0.0, 8.0),
        pt_i32(100.0, 8.0),
        pt_i32(0.0, 300.0),
        pt_i32(100.0, 300.0),
        pt_i32(0.0, 600.0),
        pt_i32(100.0, 600.0),
    ]);
    net.edge(0, 1).way.name = 1;
    {
        let sw = net.edge(2, 3);
        sw.way.road_class = RoadClass::Footway as u8;
        sw.way.flags2 |= W2_SIDEWALK;
    }
    net.edge(4, 5).way.name = 2;
    {
        let wf = net.edge(6, 7);
        wf.way.road_class = RoadClass::Path as u8;
        wf.way.name = 3;
    }
    let mut g = net.build();
    g.graph_id = [0xAB; 16];
    set_strings(&mut g, &["", "Cafe Street", "Bar Street", "River Walk"]);

    let mut pts = Vec::new();
    // Morning cafes on Cafe Street (archetype 1 + bakery archetype 2 so food diversity passes)
    for i in 0..8 {
        let x = 10.0 + i as f64 * 10.0;
        let mut p = make_point(x, 2.0, Some("Cafe Street"), CH_FOOD, if i % 2 == 0 { 1 } else { 2 }, 1.5, Tier::Hallmark, false);
        p.tod_weights = parse_opening_hours_tod("07:00-15:00");
        pts.push(p);
    }
    // Nightlife bars on Bar Street (default category prior for CH_NIGHTLIFE: [0.05, 0.25, 0.85, 1.0])
    for i in 0..8 {
        let x = 10.0 + i as f64 * 10.0;
        pts.push(make_point(x, 302.0, Some("Bar Street"), CH_NIGHTLIFE, 0, 2.0, Tier::Hallmark, false));
    }

    let mut water = WaterFeatures::default();
    water.add_linear(&[pt_deg(0.0, 608.0), pt_deg(100.0, 608.0)], 1.0, false);

    let specs = default_builtin_specs();
    let built = build_character(&g, &specs, &pts, Some(&water)).unwrap();
    assert!(!built.tod_periods.is_empty());
    assert_eq!(built.tod_periods.len(), built.stats.active_edges * 2);

    // Save & reload SWCHAR01 and inspect per-edge tod nibbles!
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let out = std::env::temp_dir().join(format!("sw-build-tod-{}-{}.char", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    save_character_for(&out, g.graph_id, built.payload(&serde_json::json!({"source": "test"}))).unwrap();
    let mut g_loaded = g.clone();
    g_loaded.try_load_character(&out).unwrap();
    let _ = std::fs::remove_file(&out);

    assert!(g_loaded.has_tod());
    let cafe_nibs = g_loaded.char_tod_nibbles(0).expect("Cafe Street TOD");
    let sw_nibs = g_loaded.char_tod_nibbles(1).expect("Cafe Street sidewalk TOD");
    let bar_nibs = g_loaded.char_tod_nibbles(2).expect("Bar Street TOD");
    let wf_nibs = g_loaded.char_tod_nibbles(3).expect("Waterfront active edge");

    assert_eq!(cafe_nibs, [15, 15, 0, 0], "exact 07:00-15:00 cafe hours");
    assert_eq!(sw_nibs, [15, 15, 0, 0], "sidewalk inherits Cafe Street TOD");
    assert!(bar_nibs[3] >= 14 && bar_nibs[2] >= 12 && bar_nibs[0] <= 2, "bar prior: {bar_nibs:?}");
    assert_eq!(wf_nibs, [0, 0, 0, 0], "waterfront does not accumulate urban TOD");
}

#[test]
fn delta_varint_and_pack_loc_roundtrip() {
    use super::osm::{MISSING_LOC, decode_delta_varints, encode_delta_varints, pack_loc, unpack_loc};

    let cases: &[&[i64]] = &[
        &[],
        &[0],
        &[-1, 1, -1, 0, 12_345_678_901, 12_345_678_902, 12_345_678_800, 99],
        &[i64::MIN, i64::MAX, i64::MIN, 0, i64::MAX, -1],
    ];
    for &seq in cases {
        let mut buf = Vec::new();
        encode_delta_varints(seq, &mut buf);
        let mut decoded = Vec::with_capacity(seq.len());
        decode_delta_varints(&buf, seq.len(), |id| decoded.push(id));
        assert_eq!(decoded, seq);
    }

    // Truncated / malformed varint input never panics.
    let mut partial = Vec::new();
    decode_delta_varints(&[0x80, 0x80], 5, |id| partial.push(id));
    assert!(partial.is_empty());
    let mut overlong = Vec::new();
    decode_delta_varints(&[0x81; 16], 1, |id| overlong.push(id));
    assert!(overlong.is_empty());

    assert_eq!(unpack_loc(MISSING_LOC), None);
    for &(lon, lat) in &[
        (0, 0),
        (-1, -1),
        (1, -1),
        (-1, 1),
        (-1_800_000_000, -900_000_000),
        (1_800_000_000, 900_000_000),
        (-902_432_000, 386_036_000),
    ] {
        let packed = pack_loc(lon, lat);
        assert_ne!(packed, MISSING_LOC);
        assert_eq!(unpack_loc(packed), Some([lon, lat]));
    }
}

#[test]
fn water_filter_prunes_wilderness_and_preserves_roads_bridges_high_lat_and_antimeridian() {
    let mut net = Network::new(&[
        // 0-1: regular street near (0, 0)
        pt_i32(0.0, 0.0),
        pt_i32(100.0, 0.0),
        // 2-3: promenade bridge at (0, 2000m)
        pt_i32(0.0, 2000.0),
        pt_i32(100.0, 2000.0),
        // 4-5: high-latitude street at 82°N
        [(15.0 * 1e7) as i32, (82.0 * 1e7) as i32],
        [(15.005 * 1e7) as i32, (82.0 * 1e7) as i32],
        // 6-7: antimeridian street crossing 180°
        [(179.9995 * 1e7) as i32, (10.0 * 1e7) as i32],
        [(-179.9995 * 1e7) as i32, (10.0 * 1e7) as i32],
    ]);
    net.edge(0, 1);
    {
        let br = net.edge(2, 3);
        br.way.road_class = RoadClass::Footway as u8;
        br.way.flags |= sidewinder_core::graph::W_BRIDGE;
    }
    net.edge(4, 5);
    net.edge(6, 7);
    let g = net.build();

    let filter = WaterFilter::from_graph(&g);

    // 1. Wilderness lake 50 km away is rejected completely.
    let wild_ring = vec![
        pt_deg(50_000.0, 50_000.0),
        pt_deg(50_300.0, 50_000.0),
        pt_deg(50_300.0, 50_300.0),
        pt_deg(50_000.0, 50_300.0),
    ];
    let mut wf = WaterFeatures::default();
    assert!(!wf.add_polygon_filtered(wild_ring, Vec::new(), 1.0, 5_000.0, Some(&filter)));
    assert!(wf.segments.is_empty());
    assert!(wf.polygons.is_empty());

    // 2. Lake adjacent to regular street (no bridge): segments kept, polygon dropped.
    let street_lake = vec![pt_deg(0.0, 10.0), pt_deg(150.0, 10.0), pt_deg(150.0, 160.0), pt_deg(0.0, 160.0)];
    assert!(wf.add_polygon_filtered(street_lake, Vec::new(), 1.0, 5_000.0, Some(&filter)));
    assert!(!wf.segments.is_empty());
    assert!(wf.polygons.is_empty(), "polygon without promenade bridge should not be retained");

    // 3. Lake overlapping promenade bridge: both segments and polygon retained.
    let bridge_lake = vec![pt_deg(-20.0, 1950.0), pt_deg(120.0, 1950.0), pt_deg(120.0, 2100.0), pt_deg(-20.0, 2100.0)];
    assert!(wf.add_polygon_filtered(bridge_lake, Vec::new(), 1.0, 5_000.0, Some(&filter)));
    assert_eq!(wf.polygons.len(), 1, "polygon overlapping promenade bridge must be retained");

    // 4. Long water segment starting/ending 15 km away but passing 20 m from regular street.
    assert!(filter.segment_may_hit_road(pt_deg(-15_000.0, 20.0), pt_deg(15_000.0, 20.0)));

    // 5. High-latitude (82°N) segment 30 m east of the street is preserved despite longitude compression.
    let dlon_30m_at_82 = 30.0 / (82.0f64.to_radians().cos() * 111_320.0);
    assert!(filter.segment_may_hit_road([15.005 + dlon_30m_at_82, 81.9999], [15.005 + dlon_30m_at_82, 82.0001]));

    // 6. Antimeridian segment 20 m north of the 180°-crossing street is preserved.
    assert!(filter.segment_may_hit_road([179.9996, 10.00018], [-179.9996, 10.00018]));

    // 7. Extreme / inverted bboxes never overflow or panic.
    assert!(!filter.bbox_may_hit_road([f64::MAX, f64::MAX, f64::MIN, f64::MIN]));
    assert!(!filter.bbox_may_hit_bridge([f64::MAX, f64::MAX, f64::MIN, f64::MIN]));
    assert!(filter.bbox_may_hit_road([0.0, -1e20, 1.0, 1e20]));
    assert!(filter.bbox_may_hit_bridge([0.0, -1e20, 1.0, 1e20]));
    assert!(filter.bbox_may_hit_road([f64::NAN, 0.0, 1.0, 1.0]));
}

#[test]
fn extract_from_pbf_for_graph_matches_unfiltered_with_relation_bridge_rail_and_wilderness() {
    use sidewinder_core::snap::Snapper;
    use sidewinder_osm::test_support as osm_ts;

    let mut pbf = osm_ts::Pbf::default();
    let mut nid = 1i64;
    let mut add_node = |pbf: &mut osm_ts::Pbf, xm: f64, ym: f64, tags: &[(&str, &str)]| -> i64 {
        let id = nid;
        nid += 1;
        let [lon, lat] = pt_deg(xm, ym);
        pbf.node(id, lon, lat, tags);
        id
    };

    // Road network: Main Street (y=0), Riverwalk footway (y=200), promenade bridge across
    // a multipolygon lake (y=400), and connector road.
    let n0 = add_node(&mut pbf, 0.0, 0.0, &[]);
    let n1 = add_node(&mut pbf, 120.0, 0.0, &[]);
    let n2 = add_node(&mut pbf, 0.0, 200.0, &[]);
    let n3 = add_node(&mut pbf, 120.0, 200.0, &[]);
    let n4 = add_node(&mut pbf, 0.0, 400.0, &[]);
    let n5 = add_node(&mut pbf, 120.0, 400.0, &[]);

    // Rail barrier parallel to Main Street at y=-15m (between Main Street and POIs at y=-30m).
    let r0 = add_node(&mut pbf, -20.0, -15.0, &[]);
    let r1 = add_node(&mut pbf, 140.0, -15.0, &[]);

    // Linear river beside Riverwalk at y=210m.
    let rv0 = add_node(&mut pbf, -10.0, 210.0, &[]);
    let rv1 = add_node(&mut pbf, 130.0, 210.0, &[]);

    // Multipolygon lake relation (outer ring around y=350..470 with an inner island ring)
    // crossed by the promenade bridge at y=400.
    let lo0 = add_node(&mut pbf, -20.0, 350.0, &[]);
    let lo1 = add_node(&mut pbf, 140.0, 350.0, &[]);
    let lo2 = add_node(&mut pbf, 140.0, 470.0, &[]);
    let lo3 = add_node(&mut pbf, -20.0, 470.0, &[]);
    let li0 = add_node(&mut pbf, 40.0, 420.0, &[]);
    let li1 = add_node(&mut pbf, 80.0, 420.0, &[]);
    let li2 = add_node(&mut pbf, 80.0, 450.0, &[]);
    let li3 = add_node(&mut pbf, 40.0, 450.0, &[]);

    // Remote wilderness lake 60 km away (must be pruned by WaterFilter).
    let wl0 = add_node(&mut pbf, 60_000.0, 60_000.0, &[]);
    let wl1 = add_node(&mut pbf, 60_400.0, 60_000.0, &[]);
    let wl2 = add_node(&mut pbf, 60_400.0, 60_400.0, &[]);
    let wl3 = add_node(&mut pbf, 60_000.0, 60_400.0, &[]);

    // Urban POIs along Main Street (y=5m) and blocked POIs behind rail barrier (y=-30m).
    for i in 0..6 {
        let x = 15.0 + i as f64 * 16.0;
        add_node(
            &mut pbf,
            x,
            5.0,
            &[("amenity", "restaurant"), ("cuisine", "italian"), ("addr:street", "Main Street")],
        );
        add_node(&mut pbf, x + 5.0, 5.0, &[("amenity", "cafe"), ("opening_hours", "07:00-15:00")]);
        add_node(&mut pbf, x + 3.0, -30.0, &[("amenity", "bar")]);
    }

    pbf.way(1, &[n0, n1], &[("highway", "secondary"), ("name", "Main Street")]);
    pbf.way(2, &[n2, n3], &[("highway", "footway")]);
    pbf.way(3, &[n4, n5], &[("highway", "footway"), ("bridge", "yes")]);
    pbf.way(4, &[n0, n2, n4], &[("highway", "residential"), ("name", "Link Street")]);
    pbf.way(5, &[r0, r1], &[("railway", "rail")]);
    pbf.way(6, &[rv0, rv1], &[("waterway", "river")]);
    pbf.way(7, &[lo0, lo1, lo2, lo3, lo0], &[]);
    pbf.way(8, &[li0, li1, li2, li3, li0], &[]);
    pbf.way(9, &[wl0, wl1, wl2, wl3, wl0], &[("natural", "water")]);
    pbf.relation(10, &[(1, 7, "outer"), (1, 8, "inner")], &[("type", "multipolygon"), ("natural", "water")]);

    let file = osm_ts::File::new(&pbf.blocks());
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("sw-pbf-filter-parity-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let map_path = dir.join("town.swmap");
    let ex = crate::osm::Extract::read(&file.0, &dir).unwrap();
    let (built_graph, _) = crate::build(ex, None).unwrap();
    graph::save(&built_graph, &map_path).unwrap();
    let g = graph::load(&map_path).unwrap();

    let unfiltered = extract_from_pbf(&file.0, true, true).unwrap();
    let filtered = extract_from_pbf_for_graph(&file.0, &g, true, true).unwrap();
    assert!(
        filtered.water.segments.len() < unfiltered.water.segments.len(),
        "wilderness lake segments should be pruned"
    );
    assert!(
        filtered.water.polygons.len() < unfiltered.water.polygons.len(),
        "wilderness lake polygon should be pruned"
    );

    let specs = default_builtin_specs();
    let built_unfiltered = build_character(&g, &specs, &unfiltered.urban_points, Some(&unfiltered.water)).unwrap();

    let snapper = Snapper::try_new(&g).unwrap();
    let mut builder = CharacterBuilder::new(&g, &snapper, &specs, &filtered.water.rail_barriers).unwrap();
    for chunk in filtered.urban_points.chunks(4) {
        builder.snap_batch(chunk);
    }
    let built_filtered = builder.finish(Some(&filtered.water)).unwrap();

    assert_eq!(built_filtered.active_bits, built_unfiltered.active_bits);
    assert_eq!(built_filtered.rank_dir, built_unfiltered.rank_dir);
    assert_eq!(built_filtered.values, built_unfiltered.values);
    assert_eq!(built_filtered.tod_periods, built_unfiltered.tod_periods);
    assert_eq!(built_filtered.per_channel_pulse, built_unfiltered.per_channel_pulse);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn filtered_pbf_and_streaming_builder_match_unfiltered_bit_for_bit() {
    use sidewinder_core::snap::Snapper;

    // Build a synthetic PBF containing a nearby commercial street + lake + rail barrier +
    // promenade bridge over a lake + a distant wilderness lake 60 km away.
    let mut net = Network::new(&[
        // 0-1: Main St (0..120m, y=0)
        pt_i32(0.0, 0.0),
        pt_i32(120.0, 0.0),
        // 2-3: Riverwalk promenade (0..120m, y=100m)
        pt_i32(0.0, 100.0),
        pt_i32(120.0, 100.0),
        // 4-5: Promenade bridge spanning deep water (0..120m, y=260m)
        pt_i32(0.0, 260.0),
        pt_i32(120.0, 260.0),
    ]);
    net.edge(0, 1).way.name = 1;
    {
        let rw = net.edge(2, 3);
        rw.way.road_class = RoadClass::Path as u8;
        rw.way.name = 2;
    }
    {
        let br = net.edge(4, 5);
        br.way.road_class = RoadClass::Footway as u8;
        br.way.flags |= sidewinder_core::graph::W_BRIDGE;
    }
    let mut g = net.build();
    g.graph_id = [0xCD; 16];
    set_strings(&mut g, &["", "Main Street", "Riverwalk"]);

    let specs = default_builtin_specs();
    let mut pts = Vec::new();
    for i in 0..8 {
        let x = 10.0 + i as f64 * 12.0;
        pts.push(make_point(x, 3.0, Some("Main Street"), CH_VIBRANT, 0, 1.0, Tier::Supporting, false));
        pts.push(make_point(
            x,
            4.0,
            Some("Main Street"),
            CH_FOOD,
            if i % 2 == 0 { 0 } else { 2 },
            1.5,
            Tier::Hallmark,
            false,
        ));
    }

    // Build unfiltered vs filtered WaterFeatures with identical inputs (including wilderness lake).
    let filter = WaterFilter::from_graph(&g);
    let lake_riverwalk = vec![pt_deg(0.0, 108.0), pt_deg(120.0, 108.0), pt_deg(120.0, 200.0), pt_deg(0.0, 200.0)];
    let lake_bridge = vec![pt_deg(-10.0, 220.0), pt_deg(130.0, 220.0), pt_deg(130.0, 320.0), pt_deg(-10.0, 320.0)];
    let lake_wilderness = vec![
        pt_deg(60_000.0, 60_000.0),
        pt_deg(60_500.0, 60_000.0),
        pt_deg(60_500.0, 60_500.0),
        pt_deg(60_000.0, 60_500.0),
    ];

    let mut wf_unfiltered = WaterFeatures::default();
    wf_unfiltered.add_polygon(lake_riverwalk.clone(), Vec::new(), 1.0, 5_000.0);
    wf_unfiltered.add_polygon(lake_bridge.clone(), Vec::new(), 1.0, 5_000.0);
    wf_unfiltered.add_polygon(lake_wilderness.clone(), Vec::new(), 1.0, 5_000.0);

    let mut wf_filtered = WaterFeatures::default();
    wf_filtered.add_polygon_filtered(lake_riverwalk, Vec::new(), 1.0, 5_000.0, Some(&filter));
    wf_filtered.add_polygon_filtered(lake_bridge, Vec::new(), 1.0, 5_000.0, Some(&filter));
    wf_filtered.add_polygon_filtered(lake_wilderness, Vec::new(), 1.0, 5_000.0, Some(&filter));
    assert!(wf_filtered.polygons.len() < wf_unfiltered.polygons.len());
    assert!(wf_filtered.segments.len() < wf_unfiltered.segments.len());

    let built_unfiltered = build_character(&g, &specs, &pts, Some(&wf_unfiltered)).unwrap();

    // Stream points in tiny uneven chunks via CharacterBuilder against filtered water.
    let snapper = Snapper::try_new(&g).unwrap();
    let mut builder = CharacterBuilder::new(&g, &snapper, &specs, &wf_filtered.rail_barriers).unwrap();
    for chunk in pts.chunks(3) {
        builder.snap_batch(chunk);
    }
    let built_filtered = builder.finish(Some(&wf_filtered)).unwrap();

    assert_eq!(built_filtered.active_bits, built_unfiltered.active_bits);
    assert_eq!(built_filtered.rank_dir, built_unfiltered.rank_dir);
    assert_eq!(built_filtered.values, built_unfiltered.values);
    assert_eq!(built_filtered.tod_periods, built_unfiltered.tod_periods);
    assert_eq!(built_filtered.per_channel_pulse, built_unfiltered.per_channel_pulse);
}
