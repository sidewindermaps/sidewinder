use std::{path::PathBuf, process::Command};

#[test]
fn continental_only_landmarks_load_without_reserving_absent_calms_tiles() {
    let dir = std::env::temp_dir().join(format!("sidewinder-l03-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
    let extract = sidewinder_build::osm::Extract::read(&fixture, &dir).unwrap();
    let (g, _) = sidewinder_build::build(extract, None).unwrap();
    let path = dir.join("map.byway");
    sidewinder_core::graph::save(&g, &path).unwrap();
    for model in ["direct", "walk-chill", "walk-direct", "walk-explore", "gh-local-walk", "gh-explore-walk"] {
        let result = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
            .args(["landmarks", "--graph"])
            .arg(&path)
            .args(["--models", model, "--count", "4"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let loaded = sidewinder_core::landmarks::load_all(&sidewinder_core::landmarks::path_for(&path), &g).unwrap();
        assert_eq!(loaded.sets.len(), 1, "rebuilt {model} must load");
        assert!(loaded.tiles.is_empty());
        // Stamped even without tiles: an L02 file would be refused on maps
        // with facility facts (#60).
        assert_eq!(loaded.format, "L03");
        assert!(sidewinder_core::landmarks::pick(&loaded.sets, &sidewinder_core::cost::Params::builtin(model, None).unwrap()).is_some());
    }
    std::fs::remove_dir_all(dir).unwrap();
}
