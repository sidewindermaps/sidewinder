//! Offline Step 1 inventory: car_roads MAP [OSM_NODE ...]. No map writes.
use serde_json::{Value, json};
use sidewinder_core::{cost, coverage, elevation_holes, graph, kinds, median_links, snap};
use std::collections::{BTreeMap, BTreeSet};

fn components(g: &graph::Graph, foot: bool) -> Value {
    let can = if foot { cost::foot_usable } else { cost::bike_usable };
    let blocks = if foot { kinds::N_BLOCKS_FOOT } else { kinds::N_BLOCKS_BIKE };
    let usable = |e: usize| can(g, e as u32 * 2) || can(g, e as u32 * 2 + 1);
    let open = |v: u32| g.node_flags[v as usize] & u32::from(blocks) == 0;
    let mut parent: Vec<u32> = (0..g.n_nodes() as u32).collect();
    fn find(p: &mut [u32], mut v: u32) -> u32 {
        while p[v as usize] != v {
            p[v as usize] = p[p[v as usize] as usize];
            v = p[v as usize];
        }
        v
    }
    for e in 0..g.n_edges() {
        let (a, b) = (g.edge_from[e], g.edge_to[e]);
        if usable(e) && open(a) && open(b) {
            let (a, b) = (find(&mut parent, a), find(&mut parent, b));
            parent[a as usize] = b;
        }
    }
    let roots: Vec<_> = (0..g.n_edges())
        .map(|e| {
            if usable(e) {
                [g.edge_from[e], g.edge_to[e]].into_iter().find(|&v| open(v)).map(|v| find(&mut parent, v))
            } else {
                None
            }
        })
        .collect();
    let mut sizes = BTreeMap::<u32, usize>::new();
    for r in roots.iter().flatten() {
        *sizes.entry(*r).or_default() += 1;
    }
    let mut near = BTreeMap::<u32, BTreeSet<i64>>::new();
    for (e, root) in roots.iter().enumerate() {
        if let Some(r) = root
            && (150..=250).contains(&sizes[r])
        {
            for v in [g.edge_from[e], g.edge_to[e]] {
                if open(v) {
                    near.entry(*r).or_default().insert(g.node_osm[v as usize]);
                }
            }
        }
    }
    let s = snap::Snapper::new(g);
    let small = (0..g.n_edges()).filter(|&e| s.on_island(e as u32, foot)).count();
    json!({"small_stretches":small, "near_200": near.iter().map(|(r, nodes)| json!({"stretches":sizes[r], "nodes":nodes})).collect::<Vec<_>>()})
}

fn medians(g: &graph::Graph) -> [usize; 2] {
    let (mut candidates, mut crossings) = (0, 0);
    for a in 0..g.n_edges() as u32 * 2 {
        if let Some(c) = median_links::candidate(g, a) {
            candidates += 1;
            crossings += usize::from(!c.through_road);
        }
    }
    [candidates, crossings]
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("graph path");
    let mut g = graph::load(std::path::Path::new(&path))?;
    let nodes: BTreeSet<i64> = args.map(|x| x.parse().expect("OSM node ID")).collect();
    if !nodes.is_empty() {
        for (v, id) in g.node_osm.iter().enumerate().filter(|(_, id)| nodes.contains(id)) {
            println!(
                "{}",
                json!({"node":id,"coord":g.coord(v as u32),"flags":g.node_flags[v],"arcs":g.out_arcs(v as u32).iter().map(|&a| {
                let w=g.way_of(a);
                json!({"arc":a,"way":w.osm_id,"to":g.node_osm[g.head(a) as usize],"name":g.name(w.name),"class":w.rc().name(),"flags":w.flags,"flags2":w.flags2,"flags3":w.flags3,"bearing":g.bearing_out(a),"metres":g.edge_len[(a/2) as usize]})
            }).collect::<Vec<_>>()})
            );
        }
        return Ok(());
    }
    let mut stats = json!({
        "junctions":g.n_nodes(),"stretches":g.n_edges(),"coverage":g.coverage,
        "rider_coverage":coverage::rider_cells(&g).1,
        "cells":coverage::elevation_cells(&g).iter().map(|(&(lat,lon),&count)|json!([lat,lon,count])).collect::<Vec<_>>(),
        "holes":elevation_holes::squares(&g).iter().map(|s|json!({"lat":s.lat,"lon":s.lon,"fails":s.fails(1.0),"km":s.km,"missing_km":s.missing_km,"car_km":s.car_km,"car_missing_km":s.car_missing_km})).collect::<Vec<_>>(),
        "median":medians(&g),"bike":components(&g,false),"walk":components(&g,true),
    });
    // Count the alternative median rule alone. No weights, routes or map writes
    // use these temporary facts; only the predicate sees the changed closed bit.
    let original = g.ways;
    let mut ways = original.to_vec();
    for w in &mut ways {
        if w.is_car_only_non_trunk() {
            w.flags3 &= !graph::W3_CLOSED;
        }
    }
    g.ways = Box::leak(ways.into_boxed_slice());
    stats["median_with_car_arms"] = json!(medians(&g));
    println!("{stats}");
    Ok(())
}
