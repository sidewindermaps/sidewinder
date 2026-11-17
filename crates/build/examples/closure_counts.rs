//! cargo run --release -p sidewinder-build --example closure_counts -- YYYY-MM-DD extract.osm.pbf ...
use anyhow::{Context, Result};
use serde_json::json;
use sidewinder_build::{
    conditional::{self, Date},
    osm,
    tags::{self, Tags},
};
use sidewinder_core::graph::{W_BIKE, W_FOOT, W2_CONDITIONAL};
use sidewinder_osm::pbf::Pbf;
use std::collections::BTreeMap;
use std::path::Path;

fn count(path: &Path, date: Date) -> Result<serde_json::Value> {
    let mut counts = BTreeMap::<String, usize>::new();
    let mut changes = Vec::new();
    let mut conditions = BTreeMap::<String, usize>::new();
    let pbf = Pbf::open(path)?;
    for seq in pbf.ranges()?.ways {
        pbf.with_block(seq, |block| {
            block.ways(|w| {
                let t: Vec<_> = block.tags(w.tags).collect::<Result<_>>()?;
                let t = t.as_slice();
                let hw = t.tag("highway").unwrap_or("");
                if matches!(hw, "construction" | "proposed") {
                    *counts.entry(format!("highway_{hw}")).or_default() += 1;
                }
                if !osm::ROUTABLE.contains(&hw) && !(hw.is_empty() && tags::is_ferry(t)) {
                    return Ok(());
                }
                *counts.entry("candidate_ways".into()).or_default() += 1;
                if t.tag("construction").is_some() {
                    *counts.entry("ordinary_highway_construction".into()).or_default() += 1;
                }
                if !conditional::KEYS.iter().any(|k| t.tag(k).is_some()) {
                    return Ok(());
                }
                *counts.entry("conditional_ways".into()).or_default() += 1;
                for k in conditional::KEYS {
                    if let Some(raw) = t.tag(k) {
                        *counts.entry(k.into()).or_default() += 1;
                        let state = raw.split_once('@').and_then(|(_, c)| conditional::condition(c, date));
                        *conditions
                            .entry(
                                match state {
                                    Some(true) => "active_date",
                                    Some(false) => "inactive_date",
                                    None => "unevaluated",
                                }
                                .into(),
                            )
                            .or_default() += 1;
                    }
                }
                let before = tags::way_info(t, w.id, &mut |_| 0).map(|x| x.0);
                let after = tags::way_info_on(t, w.id, date, &mut |_| 0).map(|x| x.0);
                if after.is_some_and(|w| w.has2(W2_CONDITIONAL)) {
                    *counts.entry("flagged_kept".into()).or_default() += 1;
                }
                let mut changed = false;
                for (name, flag) in [("bike", W_BIKE), ("foot", W_FOOT)] {
                    let (was, now) = (before.is_some_and(|w| w.has(flag)), after.is_some_and(|w| w.has(flag)));
                    if was != now {
                        *counts.entry(format!("{name}_{}", if now { "opened" } else { "closed" })).or_default() += 1;
                        changed = true;
                    }
                }
                if changed {
                    changes.push(json!({"way":w.id, "tags":t.iter().copied().collect::<BTreeMap<_,_>>() }));
                }
                Ok(())
            })
        })?;
    }
    Ok(json!({"extract":path.file_name().unwrap().to_string_lossy(), "date":date.to_string(), "counts":counts, "condition_tags":conditions, "changed":changes}))
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let date = Date::parse(&args.next().context("expected date then extracts")?)?;
    for path in args {
        println!("{}", count(Path::new(&path), date)?);
    }
    Ok(())
}
