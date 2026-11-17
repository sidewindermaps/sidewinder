//! Count via-way relations and check their member ways with Sidewinder's bike tags.
//! cargo run --release -p sidewinder-build --example restriction_counts -- extract.osm.pbf ...
use anyhow::Result;
use serde_json::json;
use sidewinder_build::tags;
use sidewinder_core::graph::W_BIKE;
use sidewinder_osm::pbf::{Pbf, Ty};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

fn count(path: &Path) -> Result<serde_json::Value> {
    let mut total = 0;
    let mut nodes = 0;
    let mut rows = Vec::new();
    let mut ways = HashMap::new();
    let pbf = Pbf::open(path)?;
    let ranges = pbf.ranges()?;
    for seq in ranges.relations {
        pbf.with_block(seq, |block| {
            block.relations(|r| {
                let tags: Vec<_> = block.tags(r.tags).collect::<Result<_>>()?;
                let value = |k| tags.iter().find(|(key, _)| *key == k).map(|(_, v)| *v);
                if value("type") != Some("restriction") {
                    return Ok(());
                }
                total += 1;
                let members: Vec<_> = r.members().collect::<Result<_>>()?;
                let via: Vec<_> = members.iter().filter(|m| block.strings.try_get(m.role) == Some("via")).collect();
                if via.iter().any(|m| m.kind == Ty::Node) {
                    nodes += 1;
                }
                if !via.iter().any(|m| m.kind == Ty::Way) {
                    return Ok(());
                }
                let kind = value("restriction:bicycle").or_else(|| value("restriction"));
                let exempt = value("except").is_some_and(|v| v.split(';').any(|s| s.trim() == "bicycle"));
                let conditional = value("restriction:conditional").is_some() || value("restriction:bicycle:conditional").is_some();
                let ids: Vec<_> = members.iter().filter(|m| m.kind == Ty::Way).map(|m| m.id).collect();
                for &id in &ids {
                    ways.insert(id, None);
                }
                rows.push((
                    r.id,
                    kind.unwrap_or("vehicle-specific or conditional").to_string(),
                    exempt,
                    ids,
                    via.len(),
                    conditional,
                ));
                Ok(())
            })
        })?;
    }
    for seq in ranges.ways {
        pbf.with_block(seq, |block| {
            block.ways(|w| {
                if let Some(bike) = ways.get_mut(&w.id) {
                    let tags: Vec<_> = block.tags(w.tags).collect::<Result<_>>()?;
                    *bike = Some(tags::way_info(tags.as_slice(), w.id, &mut |_| 0).is_some_and(|(w, _)| w.has(W_BIKE)));
                }
                Ok(())
            })
        })?;
    }
    let mut kinds = BTreeMap::<String, usize>::new();
    let mut bike_kinds = BTreeMap::<String, usize>::new();
    let mut all_bike = 0;
    let mut any_bike = 0;
    let mut missing = 0;
    let mut except_bicycle = 0;
    let mut relevant_ids = Vec::new();
    for (id, kind, exempt, ids, _, conditional) in &rows {
        *kinds.entry(kind.clone()).or_default() += 1;
        let all = !ids.is_empty() && ids.iter().all(|id| ways[id] == Some(true));
        any_bike += usize::from(ids.iter().any(|id| ways[id] == Some(true)));
        missing += usize::from(ids.iter().any(|id| ways[id].is_none()));
        all_bike += usize::from(all);
        except_bicycle += usize::from(*exempt);
        if all && !exempt && !conditional && sidewinder_build::via_kind_supported(kind) {
            *bike_kinds.entry(kind.clone()).or_default() += 1;
            relevant_ids.push(*id);
        }
    }
    Ok(
        json!({"extract": path.file_name().unwrap().to_string_lossy(), "total": total, "via_node": nodes,
        "via_way": rows.len(), "share_percent": rows.len() as f64 / total as f64 * 100.0,
        "kinds": kinds, "any_member_bike": any_bike, "all_members_bike": all_bike,
        "except_bicycle": except_bicycle, "missing_member": missing,
        "multiple_via_members": rows.iter().filter(|r| r.4 > 1).count(),
        "conditional_tag": rows.iter().filter(|r| r.5).count(),
        "bike_applicable": relevant_ids.len(), "bike_kinds": bike_kinds, "bike_relation_ids": relevant_ids}),
    )
}

fn main() -> Result<()> {
    for path in std::env::args_os().skip(1) {
        println!("{}", count(Path::new(&path))?);
    }
    Ok(())
}
