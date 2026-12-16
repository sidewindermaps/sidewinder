//! Soundness, binary-loader hardening, and v4 format regression tests.
use sidewinder_core::test_support as support;

use serde_json::json;
use sidewinder_core::{
    cost::{Metric, Params},
    graph::{self, FerryInfo, Graph},
    hierarchy::{self, Junctions, OrderParams, Pool, weights},
    isochrone,
    preferences::Preferences,
    sections,
    snap::Snapper,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use support::Network;

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sidewinder-v4-soundness-{label}-{}-{}",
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
    n.edge(0, 1);
    n.edge(1, 2);
    n.edge(1, 3);
    n.build()
}

/// Write a raw section file with a custom table (allowing intentionally
/// misaligned offsets, overflowing lengths, or bad counts).
fn raw_section_file(magic: &[u8; 8], entries: &[(&str, u64, u64)], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(magic);
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for &(name, off, len) in entries {
        let mut n = [0u8; 16];
        n[..name.len().min(16)].copy_from_slice(&name.as_bytes()[..name.len().min(16)]);
        out.extend_from_slice(&n);
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
    }
    out.extend_from_slice(payload);
    out
}

#[test]
fn corrupt_truncated_and_misaligned_swmap_returns_err() {
    let dir = scratch("corrupt-swmap");
    let g = small_graph();
    let valid_path = dir.join("valid.swmap");
    graph::save(&g, &valid_path).unwrap();
    let valid_bytes = std::fs::read(&valid_path).unwrap();
    assert_eq!(&valid_bytes[..8], graph::MAGIC);

    // Truncations and wrong magics must return Err, never panic.
    for cut in [0usize, 1, 7, 8, 12, 16, 40, valid_bytes.len() / 2, valid_bytes.len() - 1] {
        let p = dir.join(format!("trunc-{cut}.swmap"));
        std::fs::write(&p, &valid_bytes[..cut]).unwrap();
        assert!(graph::load(&p).is_err(), "truncated {cut} bytes must fail");
    }
    for bad_magic in [b"BYWAYG03", b"SWMAP003", b"NOTAMAP!"] {
        let mut mutated = valid_bytes.clone();
        mutated[..8].copy_from_slice(bad_magic);
        let p = dir.join("bad-magic.swmap");
        std::fs::write(&p, &mutated).unwrap();
        assert!(graph::load(&p).is_err());
    }

    // Overflowing section count and offset+length arithmetic in parse_table.
    let mut huge_count = Vec::from(*graph::MAGIC);
    huge_count.extend_from_slice(&(u64::MAX / 32 + 1).to_le_bytes());
    assert!(sections::parse_table(&huge_count, graph::MAGIC).is_err());
    let overflow_off = raw_section_file(graph::MAGIC, &[("meta", u64::MAX - 4, 16)], &[0; 64]);
    assert!(sections::parse_table(&overflow_off, graph::MAGIC).is_err());

    // Section-level corruptions: misaligned offsets, truncated Pod arrays,
    // broken CSR monotonicity, out-of-range way index, unsorted ferries, missing graph_id.
    let secs = sections::read(&valid_path, graph::MAGIC).unwrap();

    // 1. Misaligned `node_coord` at byte offset 16 + 32*n + 1.
    let mut mis = valid_bytes.clone();
    // Bump first section's offset by +1 (breaks 4-byte alignment of node_coord).
    let off0 = u64::from_le_bytes(mis[32..40].try_into().unwrap());
    mis[32..40].copy_from_slice(&(off0 + 1).to_le_bytes());
    let len0 = u64::from_le_bytes(mis[40..48].try_into().unwrap());
    mis[40..48].copy_from_slice(&(len0.saturating_sub(1)).to_le_bytes());
    let p_mis = dir.join("misaligned.swmap");
    std::fs::write(&p_mis, &mis).unwrap();
    assert!(graph::load(&p_mis).is_err(), "misaligned node_coord must fail");

    let write_with = |name: &str, replace_sec: &str, bytes: Option<&[u8]>| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = secs.iter().filter(|(k, _)| k.as_str() != replace_sec).map(|(k, v)| (k.as_str(), *v)).collect();
        if let Some(b) = bytes {
            out.push((replace_sec, b));
        }
        let p = dir.join(format!("{name}.swmap"));
        sections::write(&p, graph::MAGIC, &out).unwrap();
        p
    };

    // 2. Missing graph_id and bad graph_id length.
    assert!(graph::load(&write_with("no-id", "graph_id", None)).is_err());
    assert!(graph::load(&write_with("short-id", "graph_id", Some(&[1u8; 8]))).is_err());

    // 3. Truncated `ways` section (not a multiple of size_of::<WayInfo>()).
    assert!(graph::load(&write_with("trunc-ways", "ways", Some(&[0u8; 13]))).is_err());

    // 4. Non-monotone `first_out`.
    let bad_first_out: [u32; 5] = [0, 3, 2, 4, 6];
    assert!(graph::load(&write_with("bad-csr", "first_out", Some(bytemuck::cast_slice(&bad_first_out)))).is_err());

    // 5. Out-of-range `edge_way`.
    let bad_edge_way: [u32; 3] = [0, 999, 2];
    assert!(graph::load(&write_with("bad-way", "edge_way", Some(bytemuck::cast_slice(&bad_edge_way)))).is_err());

    // 6. Non-monotone `str_offsets`.
    let bad_str: [u32; 3] = [0, 5, 2];
    assert!(graph::load(&write_with("bad-str", "str_offsets", Some(bytemuck::cast_slice(&bad_str)))).is_err());

    // 7. Unsorted `ferries` and out-of-range `ferries.way`.
    let unsorted_ferries = [
        FerryInfo {
            way: 2,
            duration_s: 60.0,
            length_m: 100.0,
            flags: 0,
        },
        FerryInfo {
            way: 1,
            duration_s: 60.0,
            length_m: 100.0,
            flags: 0,
        },
    ];
    assert!(graph::load(&write_with("unsorted-ferry", "ferries", Some(bytemuck::cast_slice(&unsorted_ferries)))).is_err());
    let oob_ferry = [FerryInfo {
        way: 99,
        duration_s: 60.0,
        length_m: 100.0,
        flags: 0,
    }];
    assert!(graph::load(&write_with("oob-ferry", "ferries", Some(bytemuck::cast_slice(&oob_ferry)))).is_err());

    // 8. Mismatched `node_flags` length (e.g. old u16 size).
    assert!(graph::load(&write_with("short-nflags", "node_flags", Some(&[0u8; 8]))).is_err());

    // 9. Swapped `arc_de` entries from different nodes and duplicate `arc_de` must fail.
    let mut bad_arc_de: Vec<u32> = bytemuck::cast_slice(secs["arc_de"]).to_vec();
    // Node 0 owns de 0 (edge 0->1); node 1 owns de 1 (edge 1->0), 2 (edge 1->2), 4 (edge 1->3).
    bad_arc_de.swap(0, 1);
    assert!(graph::load(&write_with("swapped-arc-de", "arc_de", Some(bytemuck::cast_slice(&bad_arc_de)))).is_err());
    let mut dup_arc_de: Vec<u32> = bytemuck::cast_slice(secs["arc_de"]).to_vec();
    dup_arc_de[2] = dup_arc_de[1];
    assert!(graph::load(&write_with("dup-arc-de", "arc_de", Some(bytemuck::cast_slice(&dup_arc_de)))).is_err());

    // 10. Negative or non-finite edge_len / WayInfo::bike_speed_fwd must fail.
    let mut bad_len: Vec<f32> = bytemuck::cast_slice(secs["edge_len"]).to_vec();
    bad_len[0] = -1.0;
    assert!(graph::load(&write_with("neg-edge-len", "edge_len", Some(bytemuck::cast_slice(&bad_len)))).is_err());
    bad_len[0] = f32::NAN;
    assert!(graph::load(&write_with("nan-edge-len", "edge_len", Some(bytemuck::cast_slice(&bad_len)))).is_err());
    let mut bad_ways: Vec<graph::WayInfo> = bytemuck::cast_slice(secs["ways"]).to_vec();
    bad_ways[0].bike_speed_fwd = -5.0;
    assert!(graph::load(&write_with("neg-way-speed", "ways", Some(bytemuck::cast_slice(&bad_ways)))).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn corrupt_and_mismatched_areas_returns_err() {
    let dir = scratch("corrupt-areas");
    let g = small_graph();
    let g_path = dir.join("g.swmap");
    graph::save(&g, &g_path).unwrap();
    let mut loaded = graph::load(&g_path).unwrap();
    let side = graph::areas_path(&g_path);

    let flags = vec![graph::AREA_PARK; loaded.n_edges()];
    let meta = serde_json::to_vec(&json!({"format": graph::AREAS_FORMAT})).unwrap();

    // Wrong magic.
    sections::write(&side, b"BYWAYA01", &[("graph_id", &loaded.graph_id), ("meta", &meta), ("edge_area", &flags)]).unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Missing graph_id.
    sections::write(&side, graph::AREAS_MAGIC, &[("meta", &meta), ("edge_area", &flags)]).unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Mismatched graph_id.
    let wrong_id = [0xEEu8; 16];
    sections::write(&side, graph::AREAS_MAGIC, &[("graph_id", &wrong_id), ("meta", &meta), ("edge_area", &flags)]).unwrap();
    let err = loaded.try_load_areas(&side).unwrap_err().to_string();
    assert!(err.contains("graph_id"), "{err}");

    // Wrong format version.
    let bad_meta = serde_json::to_vec(&json!({"format": 2})).unwrap();
    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[("graph_id", &loaded.graph_id), ("meta", &bad_meta), ("edge_area", &flags)],
    )
    .unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Wrong edge_area length.
    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[("graph_id", &loaded.graph_id), ("meta", &meta), ("edge_area", &[0u8; 1])],
    )
    .unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Truncated path_names and sights.
    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[
            ("graph_id", &loaded.graph_id),
            ("meta", &meta),
            ("edge_area", &flags),
            ("path_names", &[1u8; 5]),
        ],
    )
    .unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[("graph_id", &loaded.graph_id), ("meta", &meta), ("edge_area", &flags), ("sights", &[1u8; 7])],
    )
    .unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Out-of-range path_names.edge.
    let bad_pn = [graph::PathName {
        edge: 999,
        beside: 0,
        crosses: 0,
        beside_dm: 0,
    }];
    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[
            ("graph_id", &loaded.graph_id),
            ("meta", &meta),
            ("edge_area", &flags),
            ("path_names", bytemuck::cast_slice(&bad_pn)),
        ],
    )
    .unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Valid sidecar succeeds.
    graph::save_areas(&g_path, &flags, &[], &json!({})).unwrap();
    assert!(loaded.try_load_areas(&side).is_ok());
    assert_eq!(loaded.area(0), graph::AREA_PARK);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn corrupt_hier_and_weights_and_empty_pool_topology() {
    let dir = scratch("corrupt-hier");
    let g = small_graph();
    let g_path = dir.join("g.swmap");
    graph::save(&g, &g_path).unwrap();
    let g = graph::load(&g_path).unwrap();

    let hier_path = hierarchy::path_for(&g_path);
    let j = Junctions::of(&g);
    let order = hierarchy::junction_order(&j, &OrderParams::default());
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    h.write(&hier_path, &json!({"graph": hierarchy::stamp_of(&g)})).unwrap();

    // Empty pool (zero weight files): Pool::load succeeds and topology() NEVER panics!
    let empty_pool = Pool::load(&hier_path, &g).unwrap();
    assert!(empty_pool.profiles.is_empty());
    assert_eq!(empty_pool.topology().n_states(), h.n_states());

    // Mismatched graph_id in .hier is rejected.
    let mut other_g = g.clone();
    other_g.graph_id = [0x42; 16];
    assert!(hierarchy::load(&hier_path, &other_g).is_err());

    // Corrupt invariants in .hier: duplicate rank, non-monotone up_first, cyclic parent, out-of-range down_arc.
    let secs = sections::read(&hier_path, hierarchy::MAGIC).unwrap();
    let write_hier = |name: &str, replace_sec: &str, bytes: &[u8]| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = secs.iter().filter(|(k, _)| k.as_str() != replace_sec).map(|(k, v)| (k.as_str(), *v)).collect();
        out.push((replace_sec, bytes));
        let p = dir.join(format!("{name}.hier"));
        sections::write(&p, hierarchy::MAGIC, &out).unwrap();
        p
    };

    let dup_rank = vec![0u32; h.n_states()];
    assert!(hierarchy::load(&write_hier("dup-rank", "rank", bytemuck::cast_slice(&dup_rank)), &g).is_err());

    let mut bad_up = h.up_first.as_slice().to_vec();
    if bad_up.len() >= 3 {
        bad_up[1] = bad_up.last().copied().unwrap() + 1;
        assert!(hierarchy::load(&write_hier("bad-up", "up_first", bytemuck::cast_slice(&bad_up)), &g).is_err());
    }

    let mut bad_parent = h.parent.as_slice().to_vec();
    if !bad_parent.is_empty() {
        bad_parent[0] = 0; // self-cycle: parent[0] <= 0
        assert!(hierarchy::load(&write_hier("cycle-parent", "parent", bytemuck::cast_slice(&bad_parent)), &g).is_err());
    }

    let mut bad_down = secs["down_arc"].to_vec();
    if bad_down.len() >= 4 {
        bad_down[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(hierarchy::load(&write_hier("bad-down", "down_arc", &bad_down), &g).is_err());
    }

    // Truncated & wrong-magic .hier.
    let trunc = dir.join("trunc.hier");
    std::fs::write(&trunc, b"SWHIER04short").unwrap();
    assert!(hierarchy::load(&trunc, &g).is_err());
    let old_magic = dir.join("old.hier");
    std::fs::write(&old_magic, b"SWHIER01").unwrap();
    assert!(hierarchy::load(&old_magic, &g).is_err());

    // Weight file with wrong graph_id is refused cleanly by Pool::load.
    let loaded = hierarchy::load(&hier_path, &g).unwrap();
    let safer = Params::builtin("safer", None).unwrap();
    let profile = weights::Profile::of(&g, "safer", &safer);
    let c = weights::customize(&g, &loaded.hierarchy, loaded.down.as_ref().unwrap(), &profile);
    let w_path = weights::path_for(&hier_path, &profile);
    weights::write(&w_path, &g, loaded.id(), &profile, &c, &json!({})).unwrap();
    assert_eq!(&std::fs::read(&w_path).unwrap()[..8], weights::MAGIC);
    assert_eq!(Pool::load(&hier_path, &g).unwrap().profiles.len(), 1);

    let w_secs = sections::read(&w_path, weights::MAGIC).unwrap();
    let bad_w: Vec<(String, Vec<u8>)> = w_secs
        .iter()
        .filter(|(k, _)| k.as_str() != "graph_id")
        .map(|(k, v)| (k.clone(), v.to_vec()))
        .collect();
    let mut bad_w_refs: Vec<(&str, &[u8])> = bad_w.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
    let wrong_id = [0x99u8; 16];
    bad_w_refs.push(("graph_id", &wrong_id));
    let tmp_w = dir.join("bad_weights.tmp");
    sections::write(&tmp_w, weights::MAGIC, &bad_w_refs).unwrap();
    std::fs::rename(&tmp_w, &w_path).unwrap();
    let pool = Pool::load(&hier_path, &g).unwrap();
    assert!(pool.profiles.is_empty());
    assert_eq!(pool.refused.len(), 1);
    assert!(pool.refused[0].contains("graph_id"), "{:?}", pool.refused);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn corrupt_and_misaligned_snap_returns_err() {
    let g = small_graph();
    let good = sidewinder_core::snap::build_index(&g);
    let good_bytes: &[u8] = bytemuck::cast_slice(&good);
    assert!(Snapper::validate_bytes(good_bytes, g.n_edges()).is_ok());

    // Truncated / empty / misaligned.
    assert!(Snapper::validate_bytes(&[], g.n_edges()).is_err());
    assert!(Snapper::validate_bytes(&[0u8; 12], g.n_edges()).is_err());
    assert!(Snapper::validate_bytes(&good_bytes[1..], g.n_edges()).is_err());
    assert!(Snapper::validate_bytes(&good_bytes[..good_bytes.len() - 4], g.n_edges()).is_err());

    // Wrong edge count.
    assert!(Snapper::validate_bytes(good_bytes, g.n_edges() + 1).is_err());

    // Overflowing header word counts.
    let huge: [u32; 4] = [u32::MAX, u32::MAX, 0, g.n_edges() as u32];
    assert!(Snapper::validate_bytes(bytemuck::cast_slice(&huge), g.n_edges()).is_err());
}

#[test]
fn params_builtin_overrides_skip_serializing_if_fields_and_drops_lively() {
    let base = Params::builtin("safer", None).unwrap();
    assert_eq!(base.rules, "safer");

    let mut dials = [1.0f32; 21];
    dials[3] = 0.75;
    dials[7] = 1.25;
    let overridden = Params::builtin(
        "safer",
        Some(
            &json!({
                "fast_road_factor": 0.42,
                "class_dials": dials,
                "sidewalk_factor": 0.75,
                "quiet_unmarked_crossings": true,
            })
            .to_string(),
        ),
    )
    .unwrap();
    assert_eq!(overridden.fast_road_factor, 0.42);
    assert_eq!(overridden.class_dials, dials);
    assert_eq!(overridden.sidewalk_factor, 0.75);
    assert!(overridden.quiet_unmarked_crossings);

    // Deprecated `lively` alias is accepted on input as `vibrant` and never echoed back.
    let prefs = Preferences::from_value(sidewinder_core::preferences::Mode::Walk, &json!({"lively": 0.6})).unwrap();
    let echoed = prefs.echo();
    assert!(echoed.get("vibrant").is_some(), "{echoed}");
    assert!(echoed.get("lively").is_none(), "deprecated lively must not be echoed: {echoed}");
}

#[test]
fn isochrone_handles_nan_band_without_panicking() {
    let shape = isochrone::Shape {
        cell: 50.0,
        buffer: 100.0,
        speed: 4.0,
        tolerance: 10.0,
        min_hole: 500.0,
        max_vertices: 5000,
    };
    let run = 0..2;
    let bands = isochrone::areas(
        &[([0.0, 0.0], 0.0), ([0.001, 0.0], 10.0)],
        std::slice::from_ref(&run),
        &[],
        &[f32::NAN, 60.0, -5.0],
        &shape,
    );
    assert_eq!(bands.len(), 3);
    assert!(bands[0].is_empty());
    assert!(bands[2].is_empty());
}

#[test]
fn v4_spare_flags_and_ferries_section_round_trip() {
    let dir = scratch("v4-fields");
    let mut n = Network::new(&[[0, 0], [10_000, 0], [20_000, 0]]);
    n.edge(0, 1);
    let f = n.edge(1, 2);
    f.way.flags = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD | graph::W_FOOT | graph::W_FERRY;
    f.way.bike_speed_fwd = 0.0;
    f.way.bike_speed_bwd = 0.0;
    let mut g = n.build();
    // Set spare high bit in node_flags (u32), spare way_flags (u32), and explicit FerryInfo.
    let mut nf = g.node_flags.to_vec();
    nf[1] |= 1 << 20;
    g.node_flags = nf.leak();
    g.way_flags = Box::leak(vec![0x1234_5678u32, 0xDEAD_BEEFu32].into_boxed_slice());
    g.ferries = Box::leak(
        vec![FerryInfo {
            way: 1,
            duration_s: 900.0,
            length_m: 1500.0,
            flags: 0,
        }]
        .into_boxed_slice(),
    );

    let path = dir.join("fields.swmap");
    graph::save(&g, &path).unwrap();
    let loaded = graph::load(&path).unwrap();

    assert_eq!(loaded.node_flags[1] & (1 << 20), 1 << 20);
    assert_eq!(loaded.way_flags, &[0x1234_5678, 0xDEAD_BEEF]);
    assert_eq!(loaded.ferries.len(), 1);
    assert_eq!(loaded.ferries[0].way, 1);
    assert_eq!(loaded.ferries[0].duration_s, 900.0);
    assert_eq!(loaded.way_info(1).bike_speed_fwd, 0.0, "ferry speed fields stay un-overloaded");
    assert_eq!(loaded.way_info(1).bike_speed_bwd, 0.0);
    let m = Metric::lazy(&loaded, Params::builtin("safer", None).unwrap());
    // 1500 m / 900 s = 6 km/h -> (6 / 1.4).round() = 4 km/h -> edge_len / (4 / 3.6).
    let expected_s = loaded.edge_len(1) / (4.0 / 3.6);
    assert!(
        (m.seconds(2) - expected_s).abs() < 0.5,
        "ferry duration from ferries table: {} vs {expected_s}",
        m.seconds(2)
    );
    let mut no_ferry = loaded.clone();
    no_ferry.ferries = &[];
    let m_default = Metric::lazy(&no_ferry, Params::builtin("safer", None).unwrap());
    assert!(m_default.seconds(2) > m.seconds(2) * 1.5, "without FerryInfo falls back to slow short ferry");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn validate_sections_rejects_corrupt_tables_strings_geom_restrictions_and_crossings() {
    let dir = scratch("validate-all");
    let mut n = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_990_000, 380_010_000],
    ]);
    n.edge(0, 1);
    n.edge(1, 2);
    n.edge(1, 3);
    let mut g = n.build();
    g.str_offsets = &[0, 0, 4];
    g.str_bytes = b"Main";
    g.car_signs = Box::leak(
        vec![sidewinder_core::car::CarSign {
            way: 0,
            destination: 1,
            destination_ref: 0,
            junction_ref: 0,
        }]
        .into_boxed_slice(),
    );
    g.car_exits = Box::leak(
        vec![
            sidewinder_core::car::CarExit {
                node: 1,
                location: 1,
                point: graph::NONE,
                ref_: 1,
                name: 0,
            },
            sidewinder_core::car::CarExit {
                node: 99,
                location: 0,
                point: 1,
                ref_: 0,
                name: 1,
            },
        ]
        .into_boxed_slice(),
    );
    g.street_context = &[[0, 0, 2], [1, 0, 2]];
    g.context_geom = &[[-900_000_000, 380_000_000], [-899_990_000, 380_000_000]];
    g.turn_bans = &[[0, 2]];
    g.car_turn_bans = &[[0, 4]];
    g.via_states = &[0]; // clone id 6
    g.via_turns = &[[0, 2, 6], [6, 4, graph::NONE]];
    g.via_back = &[[6, 0]];
    g.via_clones = &[[0, 6]];
    g.car_via_states = &[0];
    g.car_via_turns = &[[0, 2, 6], [6, 4, graph::NONE]];
    g.car_via_back = &[[6, 0]];
    g.car_via_clones = &[[0, 6]];

    let valid_path = dir.join("valid.swmap");
    graph::save(&g, &valid_path).unwrap();
    assert!(graph::load(&valid_path).is_ok());

    let secs = sections::read(&valid_path, graph::MAGIC).unwrap();
    let write_mutated = |name: &str, updates: &[(&str, &[u8])]| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = secs
            .iter()
            .filter(|(k, _)| !updates.iter().any(|(uk, _)| uk == &k.as_str()))
            .map(|(k, v)| (k.as_str(), *v))
            .collect();
        out.extend_from_slice(updates);
        let p = dir.join(format!("{name}.swmap"));
        sections::write(&p, graph::MAGIC, &out).unwrap();
        p
    };

    // 1. n_strings == 0 with non-empty ways must fail (both empty str_offsets and [0]).
    assert!(graph::load(&write_mutated("empty-str", &[("str_offsets", &[]), ("str_bytes", &[])])).is_err());
    assert!(
        graph::load(&write_mutated(
            "zero-str",
            &[("str_offsets", bytemuck::cast_slice(&[0u32])), ("str_bytes", &[])]
        ))
        .is_err()
    );

    // 2. edge_geom with < 2 points for an edge (even when total geom len matches).
    assert!(graph::load(&write_mutated("short-edge-geom", &[("edge_geom", bytemuck::cast_slice(&[0u32, 1, 4, 6]))])).is_err());

    // 3. Corrupt street_context: OOB edge, < 2 context points, OOB context_geom, unsorted/duplicate.
    assert!(graph::load(&write_mutated("ctx-oob-edge", &[("street_context", bytemuck::cast_slice(&[[99u32, 0, 2]]))])).is_err());
    assert!(graph::load(&write_mutated("ctx-short", &[("street_context", bytemuck::cast_slice(&[[0u32, 0, 1]]))])).is_err());
    assert!(graph::load(&write_mutated("ctx-oob-geom", &[("street_context", bytemuck::cast_slice(&[[0u32, 0, 9]]))])).is_err());
    assert!(
        graph::load(&write_mutated(
            "ctx-unsorted",
            &[("street_context", bytemuck::cast_slice(&[[1u32, 0, 2], [0, 0, 2]]))]
        ))
        .is_err()
    );
    assert!(
        graph::load(&write_mutated(
            "ctx-dup",
            &[("street_context", bytemuck::cast_slice(&[[0u32, 0, 2], [0, 0, 2]]))]
        ))
        .is_err()
    );

    // 4. Corrupt car_signs.
    for (label, sign) in [
        (
            "sign-way",
            sidewinder_core::car::CarSign {
                way: 99,
                destination: 0,
                destination_ref: 0,
                junction_ref: 0,
            },
        ),
        (
            "sign-dest",
            sidewinder_core::car::CarSign {
                way: 0,
                destination: 99,
                destination_ref: 0,
                junction_ref: 0,
            },
        ),
        (
            "sign-dref",
            sidewinder_core::car::CarSign {
                way: 0,
                destination: 0,
                destination_ref: 99,
                junction_ref: 0,
            },
        ),
        (
            "sign-jref",
            sidewinder_core::car::CarSign {
                way: 0,
                destination: 0,
                destination_ref: 0,
                junction_ref: 99,
            },
        ),
    ] {
        assert!(graph::load(&write_mutated(label, &[("car_signs", bytemuck::bytes_of(&sign))])).is_err());
    }

    // 5. Corrupt car_exits.
    for (label, exit) in [
        (
            "exit-ref",
            sidewinder_core::car::CarExit {
                node: 1,
                location: 0,
                point: graph::NONE,
                ref_: 99,
                name: 0,
            },
        ),
        (
            "exit-name",
            sidewinder_core::car::CarExit {
                node: 1,
                location: 0,
                point: graph::NONE,
                ref_: 0,
                name: 99,
            },
        ),
        (
            "exit-node-oob",
            sidewinder_core::car::CarExit {
                node: 1,
                location: 99,
                point: graph::NONE,
                ref_: 0,
                name: 0,
            },
        ),
        (
            "exit-edge-oob",
            sidewinder_core::car::CarExit {
                node: 1,
                location: 99,
                point: 0,
                ref_: 0,
                name: 0,
            },
        ),
        (
            "exit-pt-oob",
            sidewinder_core::car::CarExit {
                node: 1,
                location: 0,
                point: 2,
                ref_: 0,
                name: 0,
            },
        ),
    ] {
        assert!(graph::load(&write_mutated(label, &[("car_exit_points", bytemuck::bytes_of(&exit))])).is_err());
    }

    // 6. Corrupt turn_bans and car_turn_bans (OOB and unsorted).
    for sec in ["turn_bans", "car_turn_bans"] {
        assert!(graph::load(&write_mutated(&format!("{sec}-oob"), &[(sec, bytemuck::cast_slice(&[[0u32, 99]]))])).is_err());
        assert!(graph::load(&write_mutated(&format!("{sec}-unsorted"), &[(sec, bytemuck::cast_slice(&[[0u32, 4], [0, 2]]))])).is_err());
    }

    // 7. Corrupt via_* and car_via_* (OOB states, invalid NONE, unsorted).
    for prefix in ["", "car_"] {
        let turns = format!("{prefix}via_turns");
        let back = format!("{prefix}via_back");
        let clones = format!("{prefix}via_clones");
        assert!(
            graph::load(&write_mutated(
                &format!("{turns}-oob-from"),
                &[(&turns, bytemuck::cast_slice(&[[99u32, 0, 0]]))]
            ))
            .is_err()
        );
        assert!(graph::load(&write_mutated(&format!("{turns}-oob-de"), &[(&turns, bytemuck::cast_slice(&[[0u32, 6, 0]]))])).is_err());
        assert!(graph::load(&write_mutated(&format!("{turns}-oob-to"), &[(&turns, bytemuck::cast_slice(&[[0u32, 2, 7]]))])).is_err());
        assert!(
            graph::load(&write_mutated(
                &format!("{turns}-unsorted"),
                &[(&turns, bytemuck::cast_slice(&[[6u32, 4, 0], [0, 2, 6]]))]
            ))
            .is_err()
        );
        assert!(graph::load(&write_mutated(&format!("{back}-oob"), &[(&back, bytemuck::cast_slice(&[[6u32, graph::NONE]]))])).is_err());
        assert!(
            graph::load(&write_mutated(
                &format!("{back}-unsorted"),
                &[(&back, bytemuck::cast_slice(&[[6u32, 1], [6, 0]]))]
            ))
            .is_err()
        );
        assert!(graph::load(&write_mutated(&format!("{clones}-oob"), &[(&clones, bytemuck::cast_slice(&[[0u32, 7]]))])).is_err());
        assert!(
            graph::load(&write_mutated(
                &format!("{clones}-unsorted"),
                &[(&clones, bytemuck::cast_slice(&[[1u32, 6], [0, 6]]))]
            ))
            .is_err()
        );
    }

    // 8. Corrupt crossings Piece tables (OOB owner, OOB segment, unsorted key).
    use sidewinder_core::crossings::Piece;
    for sec in ["cross_streets", "cross_bridges"] {
        let oob_edge = [Piece { key: 1, owner: 99, segment: 0 }];
        let oob_seg = [Piece { key: 1, owner: 0, segment: 1 }];
        let unsorted = [Piece { key: 10, owner: 0, segment: 0 }, Piece { key: 5, owner: 0, segment: 0 }];
        assert!(graph::load(&write_mutated(&format!("{sec}-edge"), &[(sec, bytemuck::cast_slice(&oob_edge))])).is_err());
        assert!(graph::load(&write_mutated(&format!("{sec}-seg"), &[(sec, bytemuck::cast_slice(&oob_seg))])).is_err());
        assert!(graph::load(&write_mutated(&format!("{sec}-sort"), &[(sec, bytemuck::cast_slice(&unsorted))])).is_err());
    }
    for sec in ["cross_lights", "cross_stops"] {
        let oob_node = [Piece { key: 1, owner: 99, segment: 0 }];
        let unsorted = [Piece { key: 10, owner: 0, segment: 0 }, Piece { key: 5, owner: 0, segment: 0 }];
        assert!(graph::load(&write_mutated(&format!("{sec}-node"), &[(sec, bytemuck::cast_slice(&oob_node))])).is_err());
        assert!(graph::load(&write_mutated(&format!("{sec}-sort"), &[(sec, bytemuck::cast_slice(&unsorted))])).is_err());
    }

    // 9. Corrupt coverage and area rows: west > east, east == i32::MAX, lat == i32::MAX, unsorted/overlapping.
    for sec in ["coverage", "area"] {
        assert!(graph::load(&write_mutated(&format!("{sec}-inv"), &[(sec, bytemuck::cast_slice(&[[0i32, 5, 4]]))])).is_err());
        assert!(
            graph::load(&write_mutated(
                &format!("{sec}-east-max"),
                &[(sec, bytemuck::cast_slice(&[[0i32, 0, i32::MAX]]))]
            ))
            .is_err()
        );
        assert!(graph::load(&write_mutated(&format!("{sec}-lat-max"), &[(sec, bytemuck::cast_slice(&[[i32::MAX, 0, 1]]))])).is_err());
        assert!(
            graph::load(&write_mutated(
                &format!("{sec}-unsorted"),
                &[(sec, bytemuck::cast_slice(&[[2i32, 0, 1], [1, 0, 1]]))]
            ))
            .is_err()
        );
        assert!(
            graph::load(&write_mutated(
                &format!("{sec}-overlap"),
                &[(sec, bytemuck::cast_slice(&[[1i32, 0, 5], [1, 5, 7]]))]
            ))
            .is_err()
        );
    }

    // 10. Unsorted binary-searched auxiliary tables: facility_facts, riding_speeds, rider_ways,
    // car_ends, bike_ends, foot_ends, car_exits, car_signs.
    let unsorted_ff = [
        graph::FacilityFacts {
            way: 0,
            surface: 0,
            speed: 15.0,
            against: 1,
            ..Default::default()
        },
        graph::FacilityFacts {
            way: 0,
            surface: 0,
            speed: 15.0,
            against: 0,
            ..Default::default()
        },
    ];
    assert!(graph::load(&write_mutated("ff-unsorted", &[("facility_facts", bytemuck::cast_slice(&unsorted_ff))])).is_err());
    let neg_ff = [graph::FacilityFacts {
        way: 0,
        surface: 0,
        speed: -1.0,
        against: 0,
        ..Default::default()
    }];
    assert!(graph::load(&write_mutated("ff-neg", &[("facility_facts", bytemuck::cast_slice(&neg_ff))])).is_err());

    let unsorted_rs = [
        graph::RidingSpeed { way: 2, fwd: 15.0, bwd: 15.0 },
        graph::RidingSpeed { way: 1, fwd: 15.0, bwd: 15.0 },
    ];
    assert!(graph::load(&write_mutated("rs-unsorted", &[("riding_speeds", bytemuck::cast_slice(&unsorted_rs))])).is_err());
    let neg_rs = [graph::RidingSpeed { way: 0, fwd: 15.0, bwd: -2.0 }];
    assert!(graph::load(&write_mutated("rs-neg", &[("riding_speeds", bytemuck::cast_slice(&neg_rs))])).is_err());

    let unsorted_rw = [
        sidewinder_core::rider_ends::RiderWay { way: 2, ..Default::default() },
        sidewinder_core::rider_ends::RiderWay { way: 1, ..Default::default() },
    ];
    assert!(graph::load(&write_mutated("rw-unsorted", &[("rider_ways", bytemuck::cast_slice(&unsorted_rw))])).is_err());

    for sec in ["car_ends", "bike_ends", "foot_ends"] {
        assert!(graph::load(&write_mutated(&format!("{sec}-unsorted"), &[(sec, bytemuck::cast_slice(&[[2u32, 1], [1, 1]]))])).is_err());
    }

    let unsorted_exits = [
        sidewinder_core::car::CarExit {
            node: 99,
            location: 1,
            point: graph::NONE,
            ref_: 0,
            name: 0,
        },
        sidewinder_core::car::CarExit {
            node: 1,
            location: 0,
            point: graph::NONE,
            ref_: 0,
            name: 0,
        },
    ];
    assert!(graph::load(&write_mutated("exits-unsorted", &[("car_exit_points", bytemuck::cast_slice(&unsorted_exits))])).is_err());

    let unsorted_signs = [
        sidewinder_core::car::CarSign {
            way: 2,
            destination: 0,
            destination_ref: 0,
            junction_ref: 0,
        },
        sidewinder_core::car::CarSign {
            way: 1,
            destination: 0,
            destination_ref: 0,
            junction_ref: 0,
        },
    ];
    assert!(graph::load(&write_mutated("signs-unsorted", &[("car_signs", bytemuck::cast_slice(&unsorted_signs))])).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn areas_oom_parks_and_pinned_set_validation() {
    let dir = scratch("areas-pin");
    let g = small_graph();
    let g_path = dir.join("g.swmap");
    graph::save(&g, &g_path).unwrap();
    let mut loaded = graph::load(&g_path).unwrap();

    // OOM park polygon in .areas is rejected by try_load_areas without leaking.
    let side = graph::areas_path(&g_path);
    let oom_parks = [sidewinder_core::parks::Park {
        name: "OOM".into(),
        outer: vec![[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0], [0.0, 0.0]],
        holes: vec![],
    }];
    let flags = vec![0u8; loaded.n_edges()];
    graph::save_areas_with_parks(&g_path, &flags, &[], &json!({}), &oom_parks).unwrap();
    assert!(loaded.try_load_areas(&side).is_err());

    // Valid .swmap + valid .areas succeeds in pinned_set.
    graph::save_areas(&g_path, &flags, &[], &json!({})).unwrap();
    assert!(graph::pinned_set(&g_path).is_ok());

    // Mismatched graph_id in .areas is rejected by pinned_set.
    let meta = serde_json::to_vec(&json!({"format": graph::AREAS_FORMAT})).unwrap();
    sections::write(
        &side,
        graph::AREAS_MAGIC,
        &[("graph_id", &[0xABu8; 16]), ("meta", &meta), ("edge_area", &flags)],
    )
    .unwrap();
    assert!(graph::pinned_set(&g_path).is_err());

    // Corrupt .swmap is rejected by pinned_set.
    let bad_path = dir.join("bad.swmap");
    let secs = sections::read(&g_path, graph::MAGIC).unwrap();
    let mut out: Vec<(&str, &[u8])> = secs.iter().filter(|(k, _)| k.as_str() != "edge_geom").map(|(k, v)| (k.as_str(), *v)).collect();
    let bad_eg = [0u32, 1, 4, 6];
    out.push(("edge_geom", bytemuck::cast_slice(&bad_eg)));
    sections::write(&bad_path, graph::MAGIC, &out).unwrap();
    assert!(graph::pinned_set(&bad_path).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn hier_chordal_meta_id_and_missing_stretch_validation() {
    let dir = scratch("hier-chordal");
    // Triangle of 4 nodes 0-1-2-3 where 0 connects to 1 and 2, 1-3, 2-3.
    let mut n = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_985_000, 380_010_000],
    ]);
    n.edge(0, 1);
    n.edge(0, 2);
    n.edge(1, 3);
    n.edge(2, 3);
    let g = n.build();
    let g_path = dir.join("g.swmap");
    graph::save(&g, &g_path).unwrap();
    let g = graph::load(&g_path).unwrap();
    let hier_path = hierarchy::path_for(&g_path);
    let j = Junctions::of(&g);
    let h = hierarchy::junction_hierarchy(&j, &[0, 1, 2, 3]).unwrap();
    h.write(&hier_path, &json!({"graph": hierarchy::stamp_of(&g)})).unwrap();

    // Tampered meta["id"] is rejected even when topology and stamps are valid.
    let secs = sections::read(&hier_path, hierarchy::MAGIC).unwrap();
    let mut bad_meta: serde_json::Value = serde_json::from_slice(secs["meta"]).unwrap();
    bad_meta["id"] = json!("0000000000000000");
    let bad_meta_bytes = serde_json::to_vec(&bad_meta).unwrap();
    let mut out: Vec<(&str, &[u8])> = secs.iter().filter(|(k, _)| k.as_str() != "meta").map(|(k, v)| (k.as_str(), *v)).collect();
    out.push(("meta", &bad_meta_bytes));
    let bad_id_path = dir.join("bad-id.hier");
    sections::write(&bad_id_path, hierarchy::MAGIC, &out).unwrap();
    assert!(hierarchy::load(&bad_id_path, &g).is_err());

    // Non-chordal hierarchy: up(0)=[1,2], up(1)=[3], up(2)=[3] (missing fill arc 1->2),
    // with matching down transpose and matching meta["id"]!
    let non_chordal = hierarchy::Hierarchy {
        rank: vec![0u32, 1, 2, 3].into(),
        up_first: vec![0u32, 2, 3, 4, 4].into(),
        up_head: vec![1u32, 2, 3, 3].into(),
        parent: vec![1u32, 3, 3, graph::NONE].into(),
        original_arcs: 0,
    };
    let down = non_chordal.down();
    assert!(non_chordal.validate(&down).is_err());
    let nc_path = dir.join("non-chordal.hier");
    non_chordal.write(&nc_path, &json!({"graph": hierarchy::stamp_of(&g)})).unwrap();
    assert!(hierarchy::load(&nc_path, &g).is_err());

    // Direct exact_until on an unvalidated non-chordal Hierarchy does not panic OOB.
    let w = vec![1.0f32; g.n_edges() * 2];
    let _ = hierarchy::customize::exact_until(&non_chordal, &down, &j, &w, 0, &|| false);

    // Chordally complete hierarchy missing stretch (0, 2) of g is rejected by hierarchy::load.
    let missing_stretch = hierarchy::Hierarchy {
        rank: vec![0u32, 1, 2, 3].into(),
        up_first: vec![0u32, 1, 2, 3, 3].into(),
        up_head: vec![1u32, 3, 3].into(),
        parent: vec![1u32, 3, 3, graph::NONE].into(),
        original_arcs: 0,
    };
    let ms_down = missing_stretch.down();
    assert!(missing_stretch.validate(&ms_down).is_ok());
    let ms_path = dir.join("missing-stretch.hier");
    missing_stretch.write(&ms_path, &json!({"graph": hierarchy::stamp_of(&g)})).unwrap();
    assert!(hierarchy::load(&ms_path, &g).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn serving_hier_soundness_and_partial_down_rejection() {
    let dir = scratch("serving-hier");
    let mut n = Network::new(&[
        [-900_000_000, 380_000_000],
        [-899_990_000, 380_000_000],
        [-899_980_000, 380_000_000],
        [-899_985_000, 380_010_000],
    ]);
    n.edge(0, 1);
    n.edge(0, 2);
    n.edge(1, 3);
    n.edge(2, 3);
    let g = n.build();
    let g_path = dir.join("g.swmap");
    graph::save(&g, &g_path).unwrap();
    let g = graph::load(&g_path).unwrap();
    let j = Junctions::of(&g);
    let h = hierarchy::junction_hierarchy(&j, &[0, 1, 2, 3]).unwrap();

    let full_path = dir.join("full.hier");
    let serving_path = dir.join("serving.hier");
    let stamp = json!({"graph": hierarchy::stamp_of(&g)});
    h.write(&full_path, &stamp).unwrap();
    h.write_serving(&serving_path, &stamp).unwrap();

    // Valid serving .hier loads via both load and load_verified with identical id.
    let l_serv = hierarchy::load(&serving_path, &g).unwrap();
    assert!(!l_serv.has_down());
    assert!(l_serv.down.is_none());
    assert_eq!(l_serv.meta["has_down"], json!(false));
    assert_eq!(l_serv.id(), h.id());
    let l_serv_v = hierarchy::load_verified(&serving_path, &g).unwrap();
    assert!(!l_serv_v.has_down());
    assert_eq!(l_serv_v.id(), h.id());

    // Legacy full .hier without `meta["has_down"]` stays readable.
    let full_secs = sections::read(&full_path, hierarchy::MAGIC).unwrap();
    let mut legacy_meta: serde_json::Value = serde_json::from_slice(full_secs["meta"]).unwrap();
    legacy_meta.as_object_mut().unwrap().remove("has_down");
    let legacy_meta_bytes = serde_json::to_vec(&legacy_meta).unwrap();
    let mut legacy_out: Vec<(&str, &[u8])> = full_secs.iter().filter(|(k, _)| k.as_str() != "meta").map(|(k, v)| (k.as_str(), *v)).collect();
    legacy_out.push(("meta", &legacy_meta_bytes));
    let legacy_path = dir.join("legacy.hier");
    sections::write(&legacy_path, hierarchy::MAGIC, &legacy_out).unwrap();
    assert!(hierarchy::load(&legacy_path, &g).unwrap().has_down());

    // Any partial subset of downward sections (1 or 2 of 3) must fail closed.
    let down_secs = ["down_first", "down_head", "down_arc"];
    for mask in 1u8..7u8 {
        let keep = |k: &str| match down_secs.iter().position(|&d| d == k) {
            Some(bit) => (mask & (1 << bit)) != 0,
            None => true,
        };
        let out: Vec<(&str, &[u8])> = full_secs.iter().filter(|(k, _)| keep(k)).map(|(k, v)| (k.as_str(), *v)).collect();
        let p = dir.join(format!("partial-{mask}.hier"));
        sections::write(&p, hierarchy::MAGIC, &out).unwrap();
        assert!(hierarchy::load(&p, &g).is_err(), "partial mask {mask:#05b} must be rejected");
        assert!(hierarchy::load_verified(&p, &g).is_err(), "partial mask {mask:#05b} must be rejected");
    }

    // Mismatched meta["has_down"] flags must fail closed.
    let serv_secs = sections::read(&serving_path, hierarchy::MAGIC).unwrap();
    let mutate_serv = |name: &str, replace_sec: &str, bytes: &[u8]| -> PathBuf {
        let mut out: Vec<(&str, &[u8])> = serv_secs
            .iter()
            .filter(|(k, _)| k.as_str() != replace_sec)
            .map(|(k, v)| (k.as_str(), *v))
            .collect();
        out.push((replace_sec, bytes));
        let p = dir.join(format!("{name}.hier"));
        sections::write(&p, hierarchy::MAGIC, &out).unwrap();
        p
    };

    let write_meta_case = |base: &std::collections::HashMap<String, &[u8]>, label: &str, val: Option<serde_json::Value>| -> PathBuf {
        let mut m: serde_json::Value = serde_json::from_slice(base["meta"]).unwrap();
        match val {
            Some(v) => m["has_down"] = v,
            None => {
                m.as_object_mut().unwrap().remove("has_down");
            }
        }
        let m_bytes = serde_json::to_vec(&m).unwrap();
        let mut out: Vec<(&str, &[u8])> = base.iter().filter(|(k, _)| k.as_str() != "meta").map(|(k, v)| (k.as_str(), *v)).collect();
        out.push(("meta", &m_bytes));
        let p = dir.join(format!("{label}.hier"));
        sections::write(&p, hierarchy::MAGIC, &out).unwrap();
        p
    };
    for p in [
        write_meta_case(&serv_secs, "claim-true", Some(json!(true))),
        write_meta_case(&full_secs, "full-claim-false", Some(json!(false))),
        write_meta_case(&serv_secs, "serv-omitted-has-down", None),
        write_meta_case(&serv_secs, "serv-null-has-down", Some(serde_json::Value::Null)),
        write_meta_case(&full_secs, "full-null-has-down", Some(serde_json::Value::Null)),
        write_meta_case(&serv_secs, "serv-zero-has-down", Some(json!(0))),
        write_meta_case(&full_secs, "full-zero-has-down", Some(json!(0))),
        write_meta_case(&serv_secs, "serv-str-false-has-down", Some(json!("false"))),
        write_meta_case(&full_secs, "full-str-false-has-down", Some(json!("false"))),
    ] {
        assert!(hierarchy::load(&p, &g).is_err(), "{} must fail closed on load", p.display());
        assert!(hierarchy::load_verified(&p, &g).is_err(), "{} must fail closed on load_verified", p.display());
    }

    // Deep verification on serving .hier still enforces rank, parent, up_first, meta id, chordality, and stretch-completeness.
    let dup_rank = vec![0u32; h.n_states()];
    assert!(hierarchy::load_verified(&mutate_serv("serv-dup-rank", "rank", bytemuck::cast_slice(&dup_rank)), &g).is_err());

    let mut bad_parent = h.parent.as_slice().to_vec();
    bad_parent[0] = 0;
    assert!(hierarchy::load_verified(&mutate_serv("serv-cycle-parent", "parent", bytemuck::cast_slice(&bad_parent)), &g).is_err());

    let mut bad_up = h.up_first.as_slice().to_vec();
    bad_up[1] = bad_up.last().copied().unwrap() + 1;
    assert!(hierarchy::load_verified(&mutate_serv("serv-bad-up", "up_first", bytemuck::cast_slice(&bad_up)), &g).is_err());

    let mut bad_id: serde_json::Value = serde_json::from_slice(serv_secs["meta"]).unwrap();
    bad_id["id"] = json!("0000000000000000");
    let bad_id_bytes = serde_json::to_vec(&bad_id).unwrap();
    assert!(hierarchy::load_verified(&mutate_serv("serv-bad-id", "meta", &bad_id_bytes), &g).is_err());

    let non_chordal = hierarchy::Hierarchy {
        rank: vec![0u32, 1, 2, 3].into(),
        up_first: vec![0u32, 2, 3, 4, 4].into(),
        up_head: vec![1u32, 2, 3, 3].into(),
        parent: vec![1u32, 3, 3, graph::NONE].into(),
        original_arcs: 0,
    };
    let nc_serv = dir.join("serv-non-chordal.hier");
    non_chordal.write_serving(&nc_serv, &stamp).unwrap();
    assert!(hierarchy::load_verified(&nc_serv, &g).is_err());

    let missing_stretch = hierarchy::Hierarchy {
        rank: vec![0u32, 1, 2, 3].into(),
        up_first: vec![0u32, 1, 2, 3, 3].into(),
        up_head: vec![1u32, 3, 3].into(),
        parent: vec![1u32, 3, 3, graph::NONE].into(),
        original_arcs: 0,
    };
    let ms_serv = dir.join("serv-missing-stretch.hier");
    missing_stretch.write_serving(&ms_serv, &stamp).unwrap();
    assert!(hierarchy::load_verified(&ms_serv, &g).is_err());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn cost_overflow_cache_cap_and_canonical_params_and_snap_and_isochrone() {
    let mut n = Network::new(&[[-900_000_000, 380_000_000], [-899_990_000, 380_000_000], [-899_980_000, 380_000_000]]);
    n.flags[1] = sidewinder_core::kinds::N_SIGNALS | sidewinder_core::kinds::N_STOP | sidewinder_core::kinds::N_STOP_ALL;
    n.edge(0, 1).way.level = sidewinder_core::kinds::BUSY;
    n.edge(1, 2).way.level = sidewinder_core::kinds::BUSY;
    let g = n.build();

    // Finding 4: huge/zero/negative/NaN radius in signals_within / nearby_signals + cache cap at 8.
    assert!(sidewinder_core::cost::signals_within(&g, 0.0).is_empty());
    assert!(sidewinder_core::cost::signals_within(&g, -10.0).is_empty());
    assert!(sidewinder_core::cost::signals_within(&g, f32::NAN).is_empty());
    assert!(sidewinder_core::cost::signals_within(&g, f32::INFINITY).is_empty());
    assert!(!sidewinder_core::cost::signals_within(&g, 1e12).is_empty());
    for i in 1..=20 {
        let _ = sidewinder_core::cost::nearby_signals(&g, 30.0 + i as f32);
        let p = Params::builtin(
            "safer",
            Some(&json!({"crossing_signal_radius": 30.0 + i as f32, "cross_stop_all_factor": 0.5}).to_string()),
        )
        .unwrap();
        let _ = Metric::lazy(&g, p);
    }
    assert_eq!(g.custom_nearby_signals.lock().unwrap().len(), 8);
    assert_eq!(g.custom_nearby_stops.lock().unwrap().len(), 8);

    // crossing_signal_radius bounds in Params::builtin.
    assert!(Params::builtin("safer", Some(r#"{"crossing_signal_radius": 500.0}"#)).is_ok());
    assert!(Params::builtin("safer", Some(r#"{"crossing_signal_radius": 500.1}"#)).is_err());
    assert!(Params::builtin("safer", Some(r#"{"crossing_signal_radius": -0.1}"#)).is_err());
    assert!(Params::builtin("safer", Some(r#"{"crossing_signal_radius": 1e40}"#)).is_err());

    // Finding 9: -0.0 normalization and NaN / +-INF rejection in Params::builtin and Profile::key_hash.
    let p_pos = Params::builtin(
        "safer",
        Some(r#"{"right": 0.0, "class_dials": [0.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]}"#),
    )
    .unwrap();
    let p_neg = Params::builtin(
        "safer",
        Some(r#"{"right": -0.0, "class_dials": [-0.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]}"#),
    )
    .unwrap();
    assert!(!p_neg.right.is_sign_negative());
    assert!(!p_neg.class_dials[0].is_sign_negative());
    assert_eq!(
        weights::Profile::of(&g, "safer", &p_pos).key_hash(),
        weights::Profile::of(&g, "safer", &p_neg).key_hash()
    );
    assert!(Params::builtin("safer", Some(r#"{"right": 1e40}"#)).is_err());
    assert!(Params::builtin("safer", Some(r#"{"right": -1e40}"#)).is_err());
    assert!(Params::builtin("safer", Some(r#"{"u_turn": -1e40}"#)).is_err());
    assert!(Params::builtin("safer", Some(r#"{"u_turn": null}"#)).unwrap().u_turn.is_infinite());

    // Finding 6: NaN / non-finite / negative snap queries never panic.
    let snapper = Snapper::new(&g);
    let m = Metric::lazy(&g, p_pos);
    for bad_p in [[f64::NAN, 38.0], [-90.0, f64::NAN], [f64::INFINITY, 38.0], [1e305, 38.0]] {
        assert!(snapper.snap(&g, &m, bad_p, 100.0).is_none());
        assert!(snapper.within_radius(&g, &m, bad_p, 100.0).is_empty());
        assert!(snapper.near(&g, &m, bad_p, 100.0).is_empty());
        assert!(snapper.passing(&g, &m, bad_p, 100.0).is_empty());
    }
    for bad_m in [f64::NAN, -1.0, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(snapper.snap(&g, &m, [-90.0, 38.0], bad_m).is_none());
    }

    // Finding 11: isochrone timed_streets / along with step <= 0 or non-finite or tiny never spins.
    let src = support::at(&g, 0, 0.5);
    let mut tree = sidewinder_core::search::Tree::new(&g);
    tree.forward_time_capped(&g, &m, &src, 60.0, 2.0, 1000);
    for bad_step in [0.0, -5.0, f64::NAN, f64::INFINITY, 1e-320] {
        let res = tree.timed_streets(
            &g,
            &m,
            &src,
            sidewinder_core::search::Sampling {
                seconds: 60.0,
                step: bad_step,
                top_speed: 5.0,
                margin: 20.0,
            },
            None,
            |_, _| {},
            |_| {},
        );
        assert!(res.is_ok());
    }
}
