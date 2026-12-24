//! Soundness, binary-loader hardening, quantization, and layout tests for `SWMAP005`.
use sidewinder_core::test_support as support;

use serde_json::json;
use sidewinder_core::{
    cost::{Metric, Params},
    graph::{self, ColdWay, FORMAT_V5, FerryInfo, Graph, HotEdge, HotWay, WayInfo},
    hierarchy::{self, Junctions, OrderParams, Pool, weights},
    kinds::{self, Climb, Climb8},
    search::Search,
    sections,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use support::Network;

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sidewinder-v5-soundness-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn small_graph() -> Graph {
    let mut n = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_990_000, 380_010_000],
    ]);
    let s0 = n.edge(0, 1);
    s0.climb = Climb {
        up: 12.4,
        down: 3.1,
        avg_slope: 4.25,
        max_up_fwd: 10.5,
        max_up_bwd: 2.0,
    };
    let s1 = n.edge(1, 2);
    s1.climb = Climb {
        up: 0.0,
        down: 18.7,
        avg_slope: -6.0,
        max_up_fwd: 0.0,
        max_up_bwd: 12.25,
    };
    n.edge(1, 3);
    let mut g = n.build();
    g.str_offsets = &[0, 0, 4, 10, 17];
    g.str_bytes = b"Maingravelasphalt";
    let mut ways: Vec<_> = g.ways_iter().collect();
    ways[0].name = 1;
    ways[0].surface = 3; // asphalt (smooth)
    ways[1].name = 1;
    ways[1].surface = 2; // gravel (rough)
    ways[2].name = 0;
    g.set_v4_ways(ways.leak());
    g.graph_id = graph::compute_graph_id(&g);
    g
}

#[test]
fn climb8_quantization_bounds_symmetry_and_saturation() {
    assert_eq!(std::mem::size_of::<Climb8>(), 8);
    assert_eq!(std::mem::align_of::<Climb8>(), 2);

    // Exact integer / quarter-percent thresholds used by bike and walk cost profiles.
    for slope in [
        -127.0f32, -15.0, -10.0, -8.0, -6.0, -4.0, -2.0, 0.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 15.0, 127.0,
    ] {
        let q = Climb8::from_climb(Climb {
            up: 10.0,
            down: 5.0,
            avg_slope: slope,
            max_up_fwd: 10.0,
            max_up_bwd: 4.25,
        });
        assert_eq!(q.avg_slope(), slope, "exact avg_slope at {slope}%");
        assert_eq!(q.climb_dir(false).2, slope);
        assert_eq!(q.climb_dir(true).2, -slope);
        assert_eq!(q.climb_dir(false).3, 10.0);
        assert_eq!(q.climb_dir(true).3, 4.25);
    }

    // Dense precision grid across normal terrain.
    for i in -200i32..=200 {
        let slope = i as f32 * 0.37;
        let up = (i.unsigned_abs() as f32) * 1.33;
        let down = (i.unsigned_abs() as f32) * 0.77;
        let mf = ((i.unsigned_abs() % 60) as f32) * 0.93;
        let mb = (((i.unsigned_abs() * 7) % 60) as f32) * 0.93;
        let c = Climb {
            up,
            down,
            avg_slope: slope,
            max_up_fwd: mf,
            max_up_bwd: mb,
        };
        let q = Climb8::from_climb(c);
        let r = q.to_climb();
        assert!((r.up - up).abs() <= 0.051, "up {up} -> {}", r.up);
        assert!((r.down - down).abs() <= 0.051, "down {down} -> {}", r.down);
        assert!((r.avg_slope - slope).abs() <= 0.0021, "slope {slope} -> {}", r.avg_slope);
        assert!((r.max_up_fwd - mf).abs() <= 0.126, "max_up_fwd {mf} -> {}", r.max_up_fwd);
        assert!((r.max_up_bwd - mb).abs() <= 0.126, "max_up_bwd {mb} -> {}", r.max_up_bwd);
        let fwd = q.climb_dir(false);
        let bwd = q.climb_dir(true);
        assert_eq!(fwd.0, bwd.1);
        assert_eq!(fwd.1, bwd.0);
        assert_eq!(fwd.2, -bwd.2, "negation symmetry for {slope}");
    }

    // Saturation, negative clamping, and NaN safety.
    let sat = Climb8::from_climb(Climb {
        up: 99_999.0,
        down: -12.0,
        avg_slope: 500.0,
        max_up_fwd: 95.0,
        max_up_bwd: -3.0,
    });
    assert_eq!(sat.up_dm, u16::MAX);
    assert_eq!(sat.down_dm, 0);
    assert_eq!(sat.avg_slope_q, 32767);
    assert_eq!(sat.max_up_fwd_q, 255);
    assert_eq!(sat.max_up_bwd_q, 0);
    assert_eq!(sat.climb_dir(false).0, 6553.5);
    assert_eq!(sat.climb_dir(false).3, 63.75);

    let neg_sat = Climb8::from_climb(Climb {
        up: f32::NAN,
        down: f32::INFINITY,
        avg_slope: -500.0,
        max_up_fwd: f32::NAN,
        max_up_bwd: f32::NEG_INFINITY,
    });
    assert_eq!(neg_sat.up_dm, 0);
    assert_eq!(neg_sat.down_dm, 0, "non-finite climb values sanitize to 0");
    assert_eq!(neg_sat.avg_slope_q, -32767);
    assert_eq!(neg_sat.climb_dir(false).2, -sat.climb_dir(false).2);
    assert_eq!(neg_sat.max_up_fwd_q, 0);
    assert_eq!(neg_sat.max_up_bwd_q, 0);
}

#[test]
fn hot_cold_way_split_round_trip_and_baked_flags() {
    assert_eq!(std::mem::size_of::<HotEdge>(), 16);
    assert_eq!(std::mem::align_of::<HotEdge>(), 4);
    assert_eq!(std::mem::size_of::<HotWay>(), 32);
    assert_eq!(std::mem::align_of::<HotWay>(), 4);
    assert_eq!(std::mem::size_of::<ColdWay>(), 20);
    assert_eq!(std::mem::align_of::<ColdWay>(), 4);

    // String table: 0="", 1="Main St", 2="Oak Ave", 3="gravel", 4="asphalt", 5="cobblestone"
    let strings = ["", "Main St", "Oak Ave", "gravel", "asphalt", "cobblestone"];
    let mut str_offsets = vec![0u32];
    let mut str_bytes = Vec::new();
    for s in strings {
        str_bytes.extend_from_slice(s.as_bytes());
        str_offsets.push(str_bytes.len() as u32);
    }

    for i in 0..64u32 {
        let w = WayInfo {
            osm_id: if i % 2 == 0 {
                (i as i64 + 1) * 1_000_000_007
            } else {
                -((i as i64 + 1) * 987_654_321)
            },
            name: i % 3,
            ref_: (i + 1) % 3,
            surface: match i % 4 {
                0 => 0,
                1 => 3, // gravel (rough)
                2 => 4, // asphalt (smooth)
                _ => 5, // cobblestone (rough)
            },
            maxspeed_fwd: if i % 5 == 0 { f32::NAN } else { 30.0 + i as f32 },
            maxspeed_bwd: if i % 7 == 0 { f32::NAN } else { 25.0 + i as f32 },
            bike_priority: 0.1 + (i as f32) * 0.02,
            bike_speed_fwd: 4.0 + (i as f32) * 0.5,
            bike_speed_bwd: 2.0 + (i as f32) * 0.25,
            road_class: (i % 21) as u8,
            flags: (i * 17) as u8,
            flags2: (i * 31) as u8,
            flags3: (i * 53) as u8,
            level: (i % 4) as u8,
            infra: (i % 64) as u8,
            lanes: (i % 12) as u8,
            link: (i % 2) as u8,
            bike_net: (i % 5) as u8,
            foot: (i % 4) as u8,
            foot_priority: (i * 3) as u8,
            foot_net: (i % 5) as u8,
            mtb: (i % 8) as u8,
            sac: (i % 8) as u8,
            smoothness: (i % 16) as u8,
            max_width: (i % 250) as u8,
        };
        let (hot, cold) = graph::split_way(&w, &str_offsets, &str_bytes);
        let back = hot.to_way_info(cold);
        assert_eq!(back.osm_id, w.osm_id);
        assert_eq!(back.name, w.name);
        assert_eq!(back.ref_, w.ref_);
        assert_eq!(back.surface, w.surface);
        assert_eq!(back.maxspeed_fwd.to_bits(), w.maxspeed_fwd.to_bits());
        assert_eq!(back.maxspeed_bwd.to_bits(), w.maxspeed_bwd.to_bits());
        assert_eq!(back.bike_priority.to_bits(), w.bike_priority.to_bits());
        assert_eq!(back.bike_speed_fwd.to_bits(), w.bike_speed_fwd.to_bits());
        assert_eq!(back.bike_speed_bwd.to_bits(), w.bike_speed_bwd.to_bits());
        assert_eq!(back.road_class, w.road_class);
        assert_eq!(back.flags, w.flags);
        assert_eq!(back.flags2, w.flags2);
        assert_eq!(back.flags3, w.flags3);
        assert_eq!(back.level, w.level);
        assert_eq!(back.infra, w.infra);
        assert_eq!(back.lanes, w.lanes);
        assert_eq!(back.link, w.link);
        assert_eq!(back.bike_net, w.bike_net);
        assert_eq!(back.foot, w.foot);
        assert_eq!(back.foot_priority, w.foot_priority);
        assert_eq!(back.foot_net, w.foot_net);
        assert_eq!(back.mtb, w.mtb);
        assert_eq!(back.sac, w.sac);
        assert_eq!(back.smoothness, w.smoothness);
        assert_eq!(back.max_width, w.max_width);

        // Baked flags match runtime string checks.
        let expected_rough = kinds::is_rough(strings[w.surface as usize]);
        assert_eq!(hot.is_rough(), expected_rough, "rough flag for {}", strings[w.surface as usize]);
        let expected_named = !strings[w.name as usize].is_empty();
        assert_eq!(hot.has_name(), expected_named);
        assert_eq!(hot.name_tag != 0, expected_named);
    }
}

#[test]
fn corrupt_truncated_and_misaligned_swmap_v5_returns_err() {
    let dir = scratch("corrupt-v5");
    let g = small_graph();
    let valid_path = dir.join("valid-v5.swmap");
    graph::save_v5(&g, &valid_path).unwrap();
    let valid_bytes = std::fs::read(&valid_path).unwrap();
    assert_eq!(&valid_bytes[..8], graph::MAGIC_V5);

    let loaded = graph::load_verified(&valid_path).unwrap();
    assert_eq!(loaded.format(), FORMAT_V5);
    assert!(loaded.is_v5());
    assert_eq!(loaded.n_nodes(), g.n_nodes());
    assert_eq!(loaded.n_edges(), g.n_edges());
    assert_eq!(loaded.n_ways(), g.n_ways());

    // Truncations and wrong magics must return Err, never panic.
    for cut in [0usize, 1, 7, 8, 12, 16, 40, valid_bytes.len() / 2, valid_bytes.len() - 1] {
        let p = dir.join(format!("trunc-{cut}.swmap"));
        std::fs::write(&p, &valid_bytes[..cut]).unwrap();
        assert!(graph::load(&p).is_err(), "truncated {cut} bytes must fail");
    }
    for bad_magic in [b"SWMAP003", b"SWMAP006", b"NOTAMAP!"] {
        let mut mutated = valid_bytes.clone();
        mutated[..8].copy_from_slice(bad_magic);
        let p = dir.join("bad-magic.swmap");
        std::fs::write(&p, &mutated).unwrap();
        assert!(graph::load(&p).is_err());
    }

    // Misaligned first section offset.
    let mut mis = valid_bytes.clone();
    let off0 = u64::from_le_bytes(mis[32..40].try_into().unwrap());
    mis[32..40].copy_from_slice(&(off0 + 1).to_le_bytes());
    let len0 = u64::from_le_bytes(mis[40..48].try_into().unwrap());
    mis[40..48].copy_from_slice(&(len0.saturating_sub(1)).to_le_bytes());
    let p_mis = dir.join("misaligned.swmap");
    std::fs::write(&p_mis, &mis).unwrap();
    assert!(graph::load(&p_mis).is_err());

    let secs = sections::read(&valid_path, graph::MAGIC_V5).unwrap();
    let write_with = |name: &str, replace_sec: &str, bytes: Option<&[u8]>| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = secs.iter().filter(|(k, _)| k.as_str() != replace_sec).map(|(k, v)| (k.as_str(), *v)).collect();
        if let Some(b) = bytes {
            out.push((replace_sec, b));
        }
        let p = dir.join(format!("{name}.swmap"));
        sections::write(&p, graph::MAGIC_V5, &out).unwrap();
        p
    };

    // Missing / bad graph_id.
    assert!(graph::load(&write_with("no-id", "graph_id", None)).is_err());
    assert!(graph::load(&write_with("short-id", "graph_id", Some(&[1u8; 8]))).is_err());

    // Missing / truncated v5 core sections.
    assert!(graph::load(&write_with("no-edges-hot", "edges_hot", None)).is_err());
    assert!(graph::load(&write_with("trunc-edges-hot", "edges_hot", Some(&[0u8; 10]))).is_err());
    assert!(graph::load(&write_with("short-climb-q", "edge_climb_q", Some(&[0u8; 8]))).is_err());
    assert!(graph::load(&write_with("trunc-ways-hot", "ways_hot", Some(&[0u8; 13]))).is_err());
    assert!(graph::load(&write_with("trunc-ways-cold", "ways_cold", Some(&[0u8; 13]))).is_err());
    assert!(graph::load(&write_with("mismatch-ways-cold", "ways_cold", Some(&[0u8; 20]))).is_err());

    // Corrupt HotEdge fields: OOB from, OOB to, OOB way, negative len, NaN len, Inf len.
    let base_edges: Vec<HotEdge> = bytemuck::cast_slice(secs["edges_hot"]).to_vec();
    for (label, mutate) in [
        ("oob-from", Box::new(|e: &mut HotEdge| e.from = 999) as Box<dyn Fn(&mut HotEdge)>),
        ("oob-to", Box::new(|e: &mut HotEdge| e.to = 999)),
        ("oob-way", Box::new(|e: &mut HotEdge| e.way = 999)),
        ("neg-len", Box::new(|e: &mut HotEdge| e.len = -1.0)),
        ("nan-len", Box::new(|e: &mut HotEdge| e.len = f32::NAN)),
        ("inf-len", Box::new(|e: &mut HotEdge| e.len = f32::INFINITY)),
    ] {
        let mut edges = base_edges.clone();
        mutate(&mut edges[0]);
        assert!(
            graph::load(&write_with(label, "edges_hot", Some(bytemuck::cast_slice(&edges)))).is_err(),
            "corrupt edges_hot ({label}) must fail"
        );
    }

    // Corrupt HotWay bike speeds.
    let mut bad_wh: Vec<HotWay> = bytemuck::cast_slice(secs["ways_hot"]).to_vec();
    bad_wh[0].bike_speed_fwd = -2.0;
    assert!(graph::load(&write_with("neg-wh-speed", "ways_hot", Some(bytemuck::cast_slice(&bad_wh)))).is_err());
    bad_wh[0].bike_speed_fwd = 15.0;
    bad_wh[0].bike_speed_bwd = f32::NAN;
    assert!(graph::load(&write_with("nan-wh-speed", "ways_hot", Some(bytemuck::cast_slice(&bad_wh)))).is_err());

    // Corrupt ColdWay string IDs.
    let base_wc: Vec<ColdWay> = bytemuck::cast_slice(secs["ways_cold"]).to_vec();
    for (label, mutate) in [
        ("oob-name", Box::new(|w: &mut ColdWay| w.name = 999) as Box<dyn Fn(&mut ColdWay)>),
        ("oob-ref", Box::new(|w: &mut ColdWay| w.ref_ = 999)),
        ("oob-surface", Box::new(|w: &mut ColdWay| w.surface = 999)),
    ] {
        let mut wc = base_wc.clone();
        mutate(&mut wc[0]);
        assert!(
            graph::load(&write_with(label, "ways_cold", Some(bytemuck::cast_slice(&wc)))).is_err(),
            "corrupt ways_cold ({label}) must fail"
        );
    }

    // Corrupt arc_de (tail mismatch and duplicate).
    let mut bad_arc_de: Vec<u32> = bytemuck::cast_slice(secs["arc_de"]).to_vec();
    bad_arc_de.swap(0, 1);
    assert!(graph::load(&write_with("swapped-arc-de", "arc_de", Some(bytemuck::cast_slice(&bad_arc_de)))).is_err());
    let mut dup_arc_de: Vec<u32> = bytemuck::cast_slice(secs["arc_de"]).to_vec();
    dup_arc_de[2] = dup_arc_de[1];
    assert!(graph::load(&write_with("dup-arc-de", "arc_de", Some(bytemuck::cast_slice(&dup_arc_de)))).is_err());

    // Corrupt ferries (unsorted and OOB).
    let oob_ferry = [FerryInfo {
        way: 99,
        duration_s: 60.0,
        length_m: 100.0,
        flags: 0,
    }];
    assert!(graph::load(&write_with("oob-ferry", "ferries", Some(bytemuck::cast_slice(&oob_ferry)))).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn v5_pinned_sections_exclude_cold_display_and_geometry() {
    let dir = scratch("v5-pinned");
    let g = small_graph();
    let v5_path = dir.join("g-v5.swmap");
    graph::save_v5(&g, &v5_path).unwrap();

    // Verify pinned_set on v5 includes hot routing sections and excludes cold display/geometry.
    let (pinned, missing) = graph::pinned_set(&v5_path).unwrap();
    assert!(missing.is_empty(), "all v5 search sections present: {missing:?}");
    let names: std::collections::HashSet<&str> = pinned.iter().map(|(n, _)| n.as_str()).collect();
    for hot in [
        "node_coord",
        "node_flags",
        "first_out",
        "arc_de",
        "edges_hot",
        "edge_climb_q",
        "de_bearing",
        "ways_hot",
        "ferries",
        "facility_facts",
        "riding_speeds",
        "snap",
        "near_signals",
    ] {
        assert!(names.contains(hot), "v5 pinned_set must include hot section {hot}");
    }
    for cold in [
        "ways_cold",
        "car_signs",
        "str_offsets",
        "str_bytes",
        "edge_geom",
        "geom",
        "geom_ele",
        "node_osm",
        "meta",
    ] {
        assert!(!names.contains(cold), "v5 pinned_set must exclude cold section {cold}");
    }

    // Verify Graph::pinned_sections matches.
    let loaded = graph::load(&v5_path).unwrap();
    let total_pinned_set: usize = pinned.iter().map(|(_, s)| s.len()).sum();
    let total_graph_pinned: usize = loaded.pinned_sections().iter().map(|s| s.len()).sum();
    assert_eq!(total_graph_pinned, total_pinned_set);

    // Verify on-disk table packs all hot fixed-size sections contiguously before cold sections.
    let raw = std::fs::read(&v5_path).unwrap();
    let table = sections::parse_table(&raw, graph::MAGIC_V5).unwrap();
    let off = |name: &str| table.iter().find(|(n, _)| n == name).unwrap().1.start;
    let max_hot_fixed = [
        "node_coord",
        "node_flags",
        "first_out",
        "arc_de",
        "edges_hot",
        "edge_climb_q",
        "de_bearing",
        "ways_hot",
    ]
    .into_iter()
    .map(off)
    .max()
    .unwrap();
    let min_cold = [
        "node_osm",
        "ways_cold",
        "car_signs",
        "edge_geom",
        "geom",
        "geom_ele",
        "str_offsets",
        "str_bytes",
    ]
    .into_iter()
    .map(off)
    .min()
    .unwrap();
    assert!(
        max_hot_fixed < min_cold,
        "hot fixed sections ({max_hot_fixed}) must sit contiguously before cold sections ({min_cold})"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn v5_upgrade_areas_hierarchy_weights_and_turn_table_round_trip() {
    let dir = scratch("v5-sidecars");
    let g4_mem = small_graph();
    let v4_path = dir.join("map-v4.swmap");
    graph::save(&g4_mem, &v4_path).unwrap();
    let g4 = graph::load(&v4_path).unwrap();
    assert_eq!(g4.format(), 4);

    // Write .areas sidecar for v4.
    let area_flags = vec![graph::AREA_PARK | graph::AREA_VIBRANT, graph::AREA_BUSY, 0];
    let path_names = [graph::PathName {
        edge: 2,
        beside: 1,
        crosses: 0,
        beside_dm: 120,
    }];
    graph::save_areas(&v4_path, &area_flags, &path_names, &json!({"source": "test"})).unwrap();

    // Upgrade v4 -> v5 and restamp .areas.
    let v5_path = dir.join("map-v5.swmap");
    let up = graph::upgrade_v5(&v4_path, &v5_path).unwrap();
    assert_eq!(up.old_graph_id, g4.graph_id);
    assert_ne!(up.new_graph_id, up.old_graph_id, "v5 graph_id uses distinct v5 domain");

    // Old v4 .areas must be rejected by v5 graph_id check.
    let mut g5_no_areas = graph::load_verified(&v5_path).unwrap();
    assert!(g5_no_areas.try_load_areas(&graph::areas_path(&v4_path)).is_err());

    // Restamped .areas loads cleanly on v5.
    let v5_areas = graph::areas_path(&v5_path);
    graph::restamp_areas(
        &graph::areas_path(&v4_path),
        &up.old_graph_id,
        &v5_areas,
        up.new_graph_id,
        up.n_edges,
        up.n_strings,
    )
    .unwrap();
    let g5 = graph::load_verified(&v5_path).unwrap();
    assert_eq!(g5.format(), 5);
    assert_eq!(g5.area(0), graph::AREA_PARK | graph::AREA_VIBRANT);
    assert_eq!(g5.area(1), graph::AREA_BUSY);
    assert_eq!(g5.area(2), 0);
    assert_eq!(g5.path_name(2).unwrap().beside, 1);

    // Build .hier + profile weights on v5 and verify exact routing parity with potentials.
    let hier_path = hierarchy::path_for(&v5_path);
    let j = Junctions::of(&g5);
    let order = hierarchy::junction_order(&j, &OrderParams::default());
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    h.write(&hier_path, &json!({"graph": hierarchy::stamp_of(&g5)})).unwrap();
    let loaded_h = hierarchy::load(&hier_path, &g5).unwrap();

    for name in ["safer", "direct", "walk-chill"] {
        let p = Params::builtin(name, None).unwrap();
        let prof = weights::Profile::of(&g5, name, &p);
        let c = weights::customize(&g5, &loaded_h.hierarchy, loaded_h.down.as_ref().unwrap(), &prof);
        let w_path = weights::path_for(&hier_path, &prof);
        weights::write(&w_path, &g5, loaded_h.id(), &prof, &c, &json!({})).unwrap();
    }
    let pool = Pool::load(&hier_path, &g5).unwrap();
    assert!(pool.refused.is_empty(), "{:?}", pool.refused);
    assert_eq!(pool.profiles.len(), 3);

    let p = Params::builtin("safer", None).unwrap();
    let plain = Metric::cached(&g5, p.clone());
    let with_pot = Metric::cached(&g5, p.clone()).with_potential(pool.potential_for(&g5, &p));
    assert!(with_pot.potential.is_some());
    let src = support::at(&g5, 0, 0.2);
    let dst = support::at(&g5, 1, 0.8);
    let r_plain = Search::new(&g5).route(&g5, &plain, &src, &dst).unwrap();
    let r_pot = Search::new(&g5).route(&g5, &with_pot, &src, &dst).unwrap();
    assert_eq!(r_plain.des, r_pot.des);
    assert!((r_plain.weight - r_pot.weight).abs() < 1e-4);

    // Turn-table CCH build and load on v5 (and automatic discovery by Pool::load).
    let tt_prof = hierarchy::turn_table::Profile::of(&g5, "safer", &p).unwrap();
    let tt_path = hierarchy::turn_table::path_for(&hier_path, &tt_prof);
    let tt_built = hierarchy::turn_table::customize(&g5, &loaded_h.hierarchy, loaded_h.down.as_ref().unwrap(), &tt_prof);
    hierarchy::turn_table::write(&tt_path, &g5, loaded_h.id(), &tt_prof, &tt_built, &json!({})).unwrap();
    let pool_with_tt = Pool::load(&hier_path, &g5).unwrap();
    assert!(pool_with_tt.refused.is_empty(), "{:?}", pool_with_tt.refused);
    assert!(pool_with_tt.turn_table_for(&g5, &p).is_some(), "turn-table CCH loads cleanly on SWMAP005");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn v5_synthetic_elevation_climb8_routing_parity() {
    let dir = scratch("v5-elevation");
    let mut n = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_990_000, 380_008_000],
    ]);
    // Steep direct path 0 -> 1 -> 2, gentle detour 0 -> 3 -> 2.
    let e0 = n.edge(0, 1);
    e0.climb = Climb {
        up: 9.8,
        down: 0.4,
        avg_slope: 8.63,
        max_up_fwd: 11.4,
        max_up_bwd: 1.2,
    };
    let e1 = n.edge(1, 2);
    e1.climb = Climb {
        up: 0.3,
        down: 9.7,
        avg_slope: -8.52,
        max_up_fwd: 0.9,
        max_up_bwd: 11.6,
    };
    let e2 = n.edge(0, 3);
    e2.climb = Climb {
        up: 2.1,
        down: 0.2,
        avg_slope: 1.73,
        max_up_fwd: 2.4,
        max_up_bwd: 0.5,
    };
    let e3 = n.edge(3, 2);
    e3.climb = Climb {
        up: 0.4,
        down: 2.3,
        avg_slope: -1.68,
        max_up_fwd: 0.6,
        max_up_bwd: 2.6,
    };
    let g4_mem = n.build();
    let v4_path = dir.join("hill-v4.swmap");
    let v5_path = dir.join("hill-v5.swmap");
    graph::save(&g4_mem, &v4_path).unwrap();
    graph::upgrade_v5(&v4_path, &v5_path).unwrap();
    let g4 = graph::load_verified(&v4_path).unwrap();
    let g5 = graph::load_verified(&v5_path).unwrap();

    for (model, overrides) in [
        ("safer", None),
        ("safer", Some(r#"{"hills":"avoid"}"#)),
        ("safer", Some(r#"{"hills":"seek"}"#)),
        ("direct", None),
        ("walk-chill", None),
        ("walk-chill", Some(r#"{"hills":"avoid"}"#)),
        ("walk-direct", None),
    ] {
        let p = Params::builtin(model, overrides).unwrap();
        let m4 = Metric::lazy(&g4, p.clone());
        let m5 = Metric::lazy(&g5, p);
        for de in 0..g4.n_edges() as u32 * 2 {
            let (w4, w5) = (m4.weight(de), m5.weight(de));
            let (s4, s5) = (m4.seconds(de), m5.seconds(de));
            let rel_w = (w4 - w5).abs() / w4.max(1e-6);
            let rel_s = (s4 - s5).abs() / s4.max(1e-6);
            assert!(rel_w < 0.002, "{model} {overrides:?} de {de}: weight {w4} vs {w5} (rel {rel_w})");
            assert!(rel_s < 0.002, "{model} {overrides:?} de {de}: seconds {s4} vs {s5} (rel {rel_s})");
        }
        let src = support::at(&g4, 0, 0.05);
        let dst = support::at(&g4, 1, 0.95);
        let f4 = Search::new(&g4).route(&g4, &m4, &src, &dst).unwrap();
        let f5 = Search::new(&g5).route(&g5, &m5, &src, &dst).unwrap();
        assert_eq!(f4.des, f5.des, "route parity for {model} {overrides:?}");
        let rel = (f4.weight - f5.weight).abs() / f4.weight.max(1e-6);
        assert!(rel < 0.002, "{model} {overrides:?}: route weight {} vs {}", f4.weight, f5.weight);
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

fn has_partial_files(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().contains(".partial."))
}

#[test]
fn atomic_inplace_upgrade_and_restamp_areas_no_sigbus() {
    let dir = scratch("inplace-atomic");
    let g4_mem = small_graph();
    let path = dir.join("map.swmap");
    graph::save_v4(&g4_mem, &path).unwrap();
    let g4 = graph::load_verified(&path).unwrap();
    assert_eq!(g4.format(), 4);

    let area_flags = vec![graph::AREA_PARK, graph::AREA_BUSY, graph::AREA_VIBRANT];
    graph::save_areas(&path, &area_flags, &[], &json!({"source": "inplace"})).unwrap();
    let areas = graph::areas_path(&path);

    // Same-file in-place upgrade v4 -> v5 must succeed atomically without SIGBUS.
    let up = graph::upgrade_v5(&path, &path).unwrap();
    assert_eq!(up.old_graph_id, g4.graph_id);
    assert_ne!(up.new_graph_id, up.old_graph_id);
    assert!(!has_partial_files(&dir), "no leftover .partial files after upgrade_v5");

    // Same-file in-place restamp_areas must succeed atomically without SIGBUS.
    graph::restamp_areas(&areas, &up.old_graph_id, &areas, up.new_graph_id, up.n_edges, up.n_strings).unwrap();
    assert!(!has_partial_files(&dir), "no leftover .partial files after restamp_areas");

    let g5 = graph::load_verified(&path).unwrap();
    assert_eq!(g5.format(), FORMAT_V5);
    assert_eq!(g5.graph_id, up.new_graph_id);
    assert_eq!(g5.area(0), graph::AREA_PARK);
    assert_eq!(g5.area(1), graph::AREA_BUSY);
    assert_eq!(g5.area(2), graph::AREA_VIBRANT);

    // Repeated in-place v5 -> v5 upgrade is also atomic and idempotent.
    let up2 = graph::upgrade_v5(&path, &path).unwrap();
    assert_eq!(up2.old_graph_id, up.new_graph_id);
    assert_eq!(up2.new_graph_id, up.new_graph_id);
    assert!(!has_partial_files(&dir));

    // Symlink alias targeting the same inode must also upgrade cleanly without SIGBUS.
    #[cfg(unix)]
    {
        let v4_real = dir.join("real-v4.swmap");
        graph::save_v4(&g4_mem, &v4_real).unwrap();
        let link = dir.join("alias.swmap");
        std::os::unix::fs::symlink(&v4_real, &link).unwrap();
        let up_sym = graph::upgrade_v5(&link, &v4_real).unwrap();
        assert_eq!(up_sym.new_graph_id, up.new_graph_id);
        assert_eq!(graph::load_verified(&v4_real).unwrap().format(), FORMAT_V5);
        assert_eq!(graph::load_verified(&link).unwrap().format(), FORMAT_V5);
        assert!(!has_partial_files(&dir));
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn crafted_v5_and_v4_way_invariants_rejected() {
    let dir = scratch("crafted-ways");
    let g = small_graph();

    // Overflow-proof str_at on u32::MAX and empty slices.
    assert_eq!(graph::str_at(&[0, 4], b"Main", u32::MAX), "");
    assert_eq!(graph::str_at(&[], b"", u32::MAX), "");
    assert_eq!(graph::str_at(&[0, 4], b"Main", 0), "Main");

    // SWMAP005 HotWay validation rejections.
    let v5_path = dir.join("valid-v5.swmap");
    graph::save_v5(&g, &v5_path).unwrap();
    let secs_v5 = sections::read(&v5_path, graph::MAGIC_V5).unwrap();
    let base_wh: Vec<HotWay> = bytemuck::cast_slice(secs_v5["ways_hot"]).to_vec();
    let write_v5 = |label: &str, wh: &[HotWay]| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = secs_v5
            .iter()
            .filter(|(k, _)| k.as_str() != "ways_hot")
            .map(|(k, v)| (k.as_str(), *v))
            .collect();
        out.push(("ways_hot", bytemuck::cast_slice(wh)));
        let p = dir.join(format!("v5-{label}.swmap"));
        sections::write(&p, graph::MAGIC_V5, &out).unwrap();
        p
    };

    type V5Case = (&'static str, usize, fn(&mut HotWay));
    let cases_v5: [V5Case; 13] = [
        ("level-3", 0, |w| w.rc_level_link = (w.rc_level_link & !0x60) | (3 << 5)),
        ("infra-single-5", 0, |w| w.infra = 5),
        ("infra-dir-fwd-5", 0, |w| w.infra = kinds::INFRA_BY_DIRECTION | 5),
        ("infra-dir-bwd-5", 0, |w| w.infra = kinds::INFRA_BY_DIRECTION | (5 << 3)),
        ("smooth-reserved-6", 0, |w| w.smooth_extra |= 0x40),
        ("smooth-reserved-7", 0, |w| w.smooth_extra |= 0x80),
        ("rough-false-pos", 0, |w| w.smooth_extra |= graph::HW_ROUGH),
        ("rough-false-neg", 1, |w| w.smooth_extra &= !graph::HW_ROUGH),
        ("has-name-false-neg", 0, |w| w.smooth_extra &= !graph::HW_HAS_NAME),
        ("has-name-false-pos", 2, |w| w.smooth_extra |= graph::HW_HAS_NAME),
        ("name-tag-zero-named", 0, |w| w.name_tag = 0),
        ("name-tag-wrong-named", 0, |w| w.name_tag = if w.name_tag == 1 { 2 } else { 1 }),
        ("name-tag-nonzero-unnamed", 2, |w| w.name_tag = 7),
    ];
    for (label, idx, mutate) in cases_v5 {
        let mut wh = base_wh.clone();
        mutate(&mut wh[idx]);
        let p = write_v5(label, &wh);
        assert!(graph::load_verified(&p).is_err(), "crafted v5 ({label}) must be rejected");
    }

    // SWMAP004 WayInfo level and infra rejections.
    let v4_path = dir.join("valid-v4.swmap");
    graph::save_v4(&g, &v4_path).unwrap();
    let secs_v4 = sections::read(&v4_path, graph::MAGIC).unwrap();
    let base_w4: Vec<WayInfo> = bytemuck::cast_slice(secs_v4["ways"]).to_vec();
    let write_v4 = |label: &str, ways: &[WayInfo]| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = secs_v4.iter().filter(|(k, _)| k.as_str() != "ways").map(|(k, v)| (k.as_str(), *v)).collect();
        out.push(("ways", bytemuck::cast_slice(ways)));
        let p = dir.join(format!("v4-{label}.swmap"));
        sections::write(&p, graph::MAGIC, &out).unwrap();
        p
    };

    type V4Case = (&'static str, fn(&mut WayInfo));
    let cases_v4: [V4Case; 5] = [
        ("level-3", |w| w.level = 3),
        ("level-99", |w| w.level = 99),
        ("infra-single-5", |w| w.infra = 5),
        ("infra-dir-fwd-5", |w| w.infra = kinds::INFRA_BY_DIRECTION | 5),
        ("infra-dir-bwd-5", |w| w.infra = kinds::INFRA_BY_DIRECTION | (5 << 3)),
    ];
    for (label, mutate) in cases_v4 {
        let mut ways = base_w4.clone();
        mutate(&mut ways[0]);
        let p = write_v4(label, &ways);
        assert!(graph::load_verified(&p).is_err(), "crafted v4 ({label}) must be rejected");
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn upgrade_v5_rejects_corrupt_meta_and_invalid_sections() {
    let dir = scratch("upgrade-reject");
    let g = small_graph();
    let v4_path = dir.join("valid-v4.swmap");
    graph::save_v4(&g, &v4_path).unwrap();
    let secs = sections::read(&v4_path, graph::MAGIC).unwrap();

    let write_v4_with = |label: &str, sec: &str, bytes: &[u8]| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = secs.iter().filter(|(k, _)| k.as_str() != sec).map(|(k, v)| (k.as_str(), *v)).collect();
        out.push((sec, bytes));
        let p = dir.join(format!("{label}.swmap"));
        sections::write(&p, graph::MAGIC, &out).unwrap();
        p
    };

    // Corrupt meta JSON (invalid syntax and non-object JSON).
    let bad_json = write_v4_with("bad-meta-json", "meta", b"{not valid json");
    let non_obj = write_v4_with("non-object-meta", "meta", b"[1, 2, 3]");
    let dst = dir.join("existing-dst.swmap");
    std::fs::write(&dst, b"sentinel").unwrap();
    assert!(graph::upgrade_v5(&bad_json, &dst).is_err(), "corrupt meta JSON must fail");
    assert!(graph::upgrade_v5(&non_obj, &dst).is_err(), "non-object meta JSON must fail");
    assert_eq!(std::fs::read(&dst).unwrap(), b"sentinel", "failed upgrade must not touch dst");
    assert!(!has_partial_files(&dir));

    // Corrupt v4 way string ID and level rejected by deep validation inside upgrade_v5.
    let mut bad_str_ways: Vec<WayInfo> = bytemuck::cast_slice(secs["ways"]).to_vec();
    bad_str_ways[0].surface = 999;
    let bad_str = write_v4_with("bad-way-surface", "ways", bytemuck::cast_slice(&bad_str_ways));
    assert!(graph::upgrade_v5(&bad_str, &dst).is_err());

    let mut bad_lv_ways: Vec<WayInfo> = bytemuck::cast_slice(secs["ways"]).to_vec();
    bad_lv_ways[0].level = 3;
    let bad_lv = write_v4_with("bad-way-level", "ways", bytemuck::cast_slice(&bad_lv_ways));
    assert!(graph::upgrade_v5(&bad_lv, &dst).is_err());

    assert_eq!(std::fs::read(&dst).unwrap(), b"sentinel");
    assert!(!has_partial_files(&dir));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn load_verified_rejects_invalid_bike_priority_and_maxspeed_floats() {
    let dir = scratch("way-floats");
    let g = small_graph();

    // V5: invalid bike_priority (> 1.5, NaN, Inf, negative) and negative/Inf maxspeed rejected;
    // NaN maxspeed (untagged sentinel) remains valid.
    let v5_path = dir.join("valid-v5.swmap");
    graph::save_v5(&g, &v5_path).unwrap();
    let secs_v5 = sections::read(&v5_path, graph::MAGIC_V5).unwrap();
    let base_wh: Vec<HotWay> = bytemuck::cast_slice(secs_v5["ways_hot"]).to_vec();
    let write_v5 = |label: &str, ways: &[HotWay]| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = secs_v5
            .iter()
            .filter(|(k, _)| k.as_str() != "ways_hot")
            .map(|(k, v)| (k.as_str(), *v))
            .collect();
        out.push(("ways_hot", bytemuck::cast_slice(ways)));
        let p = dir.join(format!("v5-{label}.swmap"));
        sections::write(&p, graph::MAGIC_V5, &out).unwrap();
        p
    };

    type V5Mut = (&'static str, fn(&mut HotWay));
    let bad_v5: [V5Mut; 7] = [
        ("bp-high", |w| w.bike_priority = 1.51),
        ("bp-inf", |w| w.bike_priority = f32::INFINITY),
        ("bp-nan", |w| w.bike_priority = f32::NAN),
        ("bp-neg", |w| w.bike_priority = -0.1),
        ("ms-fwd-neg", |w| w.maxspeed_fwd = -10.0),
        ("ms-fwd-inf", |w| w.maxspeed_fwd = f32::INFINITY),
        ("ms-bwd-neg", |w| w.maxspeed_bwd = -1.0),
    ];
    for (label, mutate) in bad_v5 {
        let mut ways = base_wh.clone();
        mutate(&mut ways[0]);
        let p = write_v5(label, &ways);
        assert!(graph::load_verified(&p).is_err(), "crafted v5 ({label}) must be rejected");
    }

    // Valid sentinel (NaN maxspeed + boundary bike_priority 1.5) must succeed.
    let mut ok_ways = base_wh.clone();
    ok_ways[0].bike_priority = 1.5;
    ok_ways[0].maxspeed_fwd = f32::NAN;
    ok_ways[0].maxspeed_bwd = f32::NAN;
    let p_ok = write_v5("ok-sentinel", &ok_ways);
    assert!(graph::load_verified(&p_ok).is_ok());

    // V4: invalid bike_priority / maxspeed also rejected.
    let v4_path = dir.join("valid-v4.swmap");
    graph::save_v4(&g, &v4_path).unwrap();
    let secs_v4 = sections::read(&v4_path, graph::MAGIC).unwrap();
    let mut bad_w4: Vec<WayInfo> = bytemuck::cast_slice(secs_v4["ways"]).to_vec();
    bad_w4[0].bike_priority = 2.0;
    let mut out_v4: Vec<(&str, &[u8])> = secs_v4.iter().filter(|(k, _)| k.as_str() != "ways").map(|(k, v)| (k.as_str(), *v)).collect();
    out_v4.push(("ways", bytemuck::cast_slice(&bad_w4)));
    let p_v4 = dir.join("v4-bp-high.swmap");
    sections::write(&p_v4, graph::MAGIC, &out_v4).unwrap();
    assert!(graph::load_verified(&p_v4).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}
