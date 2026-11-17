//! The drawing's stress test from the second isochrone review: 10,000
//! cases of 100 lone timed points on a lattice (xorshift64, seed 517), bands
//! 60, 120 and 180 s, by bike and on foot in turn, every third case drawn
//! again on bigger cells (30 points a band at most). Prints each case's bands
//! as a JSON line, coordinates as served, for bench/isochrone_geos.py.
//! cargo run --release -p sidewinder-server --example isochrone_stress > stress.jsonl
use serde_json::json;
use sidewinder_core::isochrone::{Shape, areas};
use sidewinder_server::isochrone::{BIKE, FOOT};

struct Xorshift(u64);
impl Xorshift {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn main() {
    let mut r = Xorshift(517);
    for case in 0..10_000 {
        let mut shape: Shape = if case % 2 == 0 { BIKE } else { FOOT };
        if case % 3 == 0 {
            shape.max_vertices = 30;
        }
        let cell = shape.cell;
        let points: Vec<([f64; 2], f32)> = (0..100)
            .map(|_| {
                let x = (r.next() * 60.0).floor() * cell;
                let y = (r.next() * 60.0).floor() * cell;
                let t = (r.next() * 200.0) as f32;
                ([-90.0 + x / 87000.0, 38.0 + y / 111195.0], t)
            })
            .collect();
        let runs: Vec<_> = (0..points.len()).map(|k| k..k + 1).collect();
        let bands = areas(&points, &runs, &[], &[60.0, 120.0, 180.0], &shape);
        println!("{}", json!({"case": case, "bands": bands}));
    }
}
