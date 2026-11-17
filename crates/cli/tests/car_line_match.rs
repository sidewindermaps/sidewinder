//! Reference-line pricing must keep partial edges and enforce driving rules.
#[path = "../../../tests/support/pbf.rs"]
mod pbf;
use serde_json::json;
use std::{path::PathBuf, process::Command};

#[test]
fn car_reference_endpoints_are_matched_without_new_trip_snap_rules() {
    let dir = std::env::temp_dir().join(format!("sidewinder-car-line-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for banned in [false, true] {
        let mut p = pbf::Pbf::default();
        for (id, lon) in [(1, -90.03), (2, -90.0), (3, -89.97)] {
            p.node(id, lon, 38., &[]);
        }
        for (id, nodes) in [(10, [1, 2]), (20, [2, 3])] {
            p.way(id, &nodes, &[("highway", "motorway"), ("maxspeed", "60"), ("surface", "asphalt")]);
        }
        if banned {
            p.relation(
                100,
                &[(1, 10, "from"), (0, 2, "via"), (1, 20, "to")],
                &[("type", "restriction"), ("restriction", "no_straight_on")],
            );
        }
        let file = pbf::File::new(&p.blocks());
        let extract = sidewinder_build::osm::Extract::read(&file.0, &dir).unwrap();
        let (g, _) = sidewinder_build::build(extract, None).unwrap();
        let map = dir.join("map.byway");
        sidewinder_core::graph::save(&g, &map).unwrap();
        let input = dir.join("lines.json");
        std::fs::write(
            &input,
            json!({
                "forward": {"coords": [[-90.01,38.],[-90.,38.],[-89.99,38.]]},
                "reverse": {"coords": [[-89.99,38.],[-90.,38.],[-90.01,38.]]},
                "partial": {"coords": [[-90.02,38.],[-90.01,38.]]}
            })
            .to_string(),
        )
        .unwrap();
        let out: PathBuf = dir.join("out.json");
        let result = Command::new(env!("CARGO_BIN_EXE_sidewinder-tools"))
            .args(["score-lines", "--model", "car", "--explain", "--graph"])
            .arg(map)
            .arg("--answers")
            .arg(input)
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let answers: serde_json::Value = serde_json::from_slice(&std::fs::read(out).unwrap()).unwrap();
        assert!(answers["reverse"]["error"].is_string());
        assert_eq!(answers["forward"]["error"].is_string(), banned);
        let partial = &answers["partial"];
        assert!((partial["matched_share"].as_f64().unwrap() - 1.).abs() < 0.001);
        let row = &partial["explanation"][0];
        assert_eq!(row["car_speed_kmh"], 54);
        assert_eq!(row["maxspeed_kmh"], 60.);
        assert_eq!(row["surface"], "asphalt");
        assert_eq!(row["car_flags"], 0);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
