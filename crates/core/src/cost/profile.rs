//! Replay actual search directions through the full computation and its
//! components. Timings include loop/dispatch overhead, measured separately;
//! component timings overlap and must not be added into a percentage profile.
use super::*;
use std::hint::black_box;
use std::time::Instant;

impl Metric<'_> {
    pub(crate) fn profile_parts(&self, dirs: &[u32]) -> serde_json::Value {
        fn time<T>(dirs: &[u32], f: impl Fn(u32) -> T) -> f64 {
            let mut samples = Vec::new();
            for _ in 0..5 {
                let start = Instant::now();
                for &de in dirs {
                    black_box(f(black_box(de)));
                }
                samples.push(start.elapsed().as_nanos() as f64 / dirs.len() as f64);
            }
            samples.sort_by(f64::total_cmp);
            samples[2]
        }
        let (g, p) = (self.g, &self.p);
        let mut memos = serde_json::Map::new();
        for slots in [1024usize, 4096, 16384, 65536] {
            let mut samples = Vec::new();
            let mut misses = 0;
            for _ in 0..5 {
                let start = Instant::now();
                let mut memo = vec![(u32::MAX, 0.0); slots];
                misses = 0;
                for &de in dirs {
                    let slot = &mut memo[de as usize & (slots - 1)];
                    if slot.0 != de {
                        *slot = (de, self.compute(de).0);
                        misses += 1;
                    }
                    black_box(slot.1);
                }
                samples.push(start.elapsed().as_nanos() as f64 / dirs.len() as f64);
            }
            samples.sort_by(f64::total_cmp);
            memos.insert(slots.to_string(), serde_json::json!({"ns": samples[2], "misses": misses, "bytes": slots * 8}));
        }
        let mut hash = std::collections::HashMap::new();
        let start = Instant::now();
        for &de in dirs {
            black_box(*hash.entry(de).or_insert_with(|| self.compute(de).0));
        }
        memos.insert(
            "hash".into(),
            serde_json::json!({"ns": start.elapsed().as_nanos() as f64 / dirs.len() as f64, "entries": hash.len(), "capacity": hash.capacity()}),
        );
        serde_json::json!({
            "calls": dirs.len(),
            "memos": memos,
            "loop_ns": time(dirs, |de| de),
            "compute_ns": time(dirs, |de| self.compute(de)),
            "access_ns": time(dirs, |de| if p.foot { (foot_priority(g, de), false) } else { bike_priority_at_least(g, de, if self.protected_infra(g.way_infra_of(de), de) { kinds::TRACK_PRIORITY } else { 0.0 }) }),
            "rules_ns": time(dirs, |de| {
                let w = g.way_hot_of(de);
                let wf = g.way_flags_of_de(de);
                match p.rules.as_str() {
                    "safer" => calm_streets(de, &w, self.protected_on(&w, de), wf),
                    "gh-direct" => direct_streets(&w, de),
                    "gh-fun" => explore_streets(&w, wf),
                    "local-walk" => walk_calm_streets(g, de, &w, p.quiet_unmarked_crossings),
                    _ => 1.0,
                }
            }),
            "settings_ns": time(dirs, |de| {
                let (way, _) = g.edge_way_len((de >> 1) as usize);
                let w = g.way_hot(way);
                let car_free = g.way_flag_bits(way) & graph::WF_CAR_FREE != 0;
                self.modifier_factors(de, way, &w, self.protected_on(&w, de), car_free, if p.foot { None } else { g.facility_of(way, w.infra, de) })
            }),
            "traffic_areas_ns": time(dirs, |de| (self.riding_level(de), g.area((de >> 1) as usize))),
            "speed_ns": time(dirs, |de| {
                let (way, len) = g.edge_way_len((de >> 1) as usize);
                let w = g.way_hot(way);
                if p.foot {
                    foot_speed(g, de, way, len, &w, p.walk_slopes)
                } else {
                    bike_speed(
                        g,
                        BikeSpeedArgs {
                            de,
                            way,
                            len,
                            wi: &w,
                            pushing_against_oneway: bike_priority(g, de).1,
                            riding: false,
                            facility: g.facility_of(way, w.infra, de),
                        },
                    )
                }
            }),
        })
    }
}
