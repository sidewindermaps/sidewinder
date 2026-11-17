use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use sidewinder_core::{cost, graph, landmark_tiles, landmarks};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    dir: PathBuf,
    path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("sidewinder-pin-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        let pbf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let extract = sidewinder_build::osm::Extract::read(&pbf, &dir).unwrap();
        let (g, _) = sidewinder_build::build(extract, None).unwrap();
        let path = dir.join("map.byway");
        graph::save(&g, &path).unwrap();
        Self { dir, path }
    }

    fn landmarks(&self, tiled: bool) -> usize {
        let output = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
            .args(["landmarks", "--graph"])
            .arg(&self.path)
            .args([
                "--models",
                "calm,direct",
                "--tiles",
                if tiled { "calm" } else { "" },
                "--count",
                "2",
                "--workers",
                "1",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let g = graph::load(&self.path).unwrap();
        let loaded = landmarks::load_all(&landmarks::path_for(&self.path), &g).unwrap();
        let calm = cost::Params::builtin("safer", None).unwrap();
        if tiled {
            // Direct's continental set is in the file too, and stays cold.
            assert_eq!(loaded.sets.len(), 1, "a continental set beside Calm's tiles");
            landmark_tiles::pick(&loaded.tiles, &calm).unwrap().0.bytes()
        } else {
            landmarks::pick(&loaded.sets, &calm).unwrap().0.bytes()
        }
    }

    fn pin(&self) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_sidewinder"))
            .args(["pin", "--graph"])
            .arg(&self.path)
            .args(["--warm", "--once"])
            .output()
            .unwrap();
        let log = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{log}");
        assert!(log.contains("GiB locked"), "{log}");
        assert!(log.contains("GiB of 1 maps"), "{log}");
        log
    }

    fn mismatched(&self) {
        self.landmarks(true);
        // Change only the map areas after the L03 stamp was written.
        let g = graph::load(&self.path).unwrap();
        graph::save_areas(&self.path, &vec![1; g.n_edges()], &[], &serde_json::json!({})).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn pin_warms_calms_continental_set() {
    let f = Fixture::new();
    let bytes = f.landmarks(false);
    assert!(bytes > 0);
    let log = f.pin();
    assert!(log.contains(&format!("{bytes} bytes (L03)")), "{log}");
    assert!(!log.contains("warning"), "{log}");
}

#[test]
fn pin_warms_l03_calms_tiles_only() {
    let f = Fixture::new();
    let bytes = f.landmarks(true);
    assert!(bytes > 0);
    let log = f.pin();
    assert!(log.contains(&format!("{bytes} bytes (L03)")), "{log}");
    assert!(!log.contains("warning"), "{log}");
}

#[test]
fn pin_keeps_graphs_when_l03_stamp_is_rejected() {
    let f = Fixture::new();
    f.mismatched();
    let log = f.pin();
    assert!(log.contains("another graph or other map areas"), "{log}");
    assert_eq!(log.lines().filter(|s| s.contains("warning")).count(), 1, "{log}");
}

#[test]
fn pin_keeps_graphs_without_landmarks() {
    let f = Fixture::new();
    let log = f.pin();
    assert!(log.contains("opening"), "{log}");
    assert_eq!(log.lines().filter(|s| s.contains("warning")).count(), 1, "{log}");
}

#[test]
fn pin_keeps_graphs_with_unknown_landmark_format() {
    let f = Fixture::new();
    std::fs::write(landmarks::path_for(&f.path), b"BYWAYL99unknown format").unwrap();
    let log = f.pin();
    assert_eq!(log.lines().filter(|s| s.contains("warning")).count(), 1, "{log}");
}

#[test]
fn pin_keeps_graphs_with_unreadable_landmarks() {
    let f = Fixture::new();
    // A directory is unconditionally unreadable as a landmark mapping, even as root.
    std::fs::create_dir(landmarks::path_for(&f.path)).unwrap();
    let log = f.pin();
    assert_eq!(log.lines().filter(|s| s.contains("warning")).count(), 1, "{log}");
}

struct HoldingPin(Child);

impl Drop for HoldingPin {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn rejected_warming_keeps_the_process_holding_all_maps_and_warms_the_next() {
    let rejected = Fixture::new();
    rejected.mismatched();
    let valid = Fixture::new();
    let bytes = valid.landmarks(false);
    let log_path = rejected.dir.join("holding.log");
    let mut pin = HoldingPin(
        Command::new(env!("CARGO_BIN_EXE_sidewinder"))
            .args(["pin", "--graph"])
            .arg(&rejected.path)
            .arg("--graph")
            .arg(&valid.path)
            .arg("--warm")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log_path).unwrap())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert!(pin.0.try_wait().unwrap().is_none(), "pin exited instead of holding locks: {log}");
        if log.contains("GiB of 2 maps") {
            assert_eq!(log.lines().filter(|s| s.contains("GiB locked")).count(), 2, "{log}");
            assert_eq!(log.lines().filter(|s| s.contains("warning")).count(), 1, "{log}");
            assert!(log.contains(&format!("{bytes} bytes (L03)")), "{log}");
            // Check the real holding path, beyond the final startup log.
            std::thread::sleep(Duration::from_millis(50));
            assert!(pin.0.try_wait().unwrap().is_none(), "{log}");
            break;
        }
        assert!(Instant::now() < deadline, "pin did not finish startup: {log}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
