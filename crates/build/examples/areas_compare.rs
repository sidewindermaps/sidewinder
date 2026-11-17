//! The map areas' features from an extract, read in Rust (`read_extract`)
//! against osmium's tags-filter and export (`extract`), as #205 measured
//! them: which features each has, and where their shapes differ.
//!
//! cargo run --release -p sidewinder-build --example areas_compare -- extract.osm.pbf WORKDIR [--list N]
//! (AREAS_DUMP=1 prints the rings of each area that differs.)
use anyhow::{Context, Result};
use sidewinder_build::map_areas::{self, Feature, Geometry};
use sidewinder_osm::pbf::Ty;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

type Ring = Vec<[f64; 2]>;

/// A ring from its lowest point, in the direction it goes.
fn rotated(r: &Ring) -> Ring {
    if r.len() < 2 {
        return r.clone();
    }
    let open = &r[..r.len() - 1];
    let k = (0..open.len())
        .min_by(|&a, &b| open[a][0].total_cmp(&open[b][0]).then(open[a][1].total_cmp(&open[b][1])))
        .unwrap();
    let mut out: Ring = open[k..].iter().chain(&open[..k]).copied().collect();
    out.push(out[0]);
    out
}

/// Polygons with each ring from its lowest point, holes and polygons sorted.
fn normal(p: &[Vec<Ring>]) -> Vec<Vec<Ring>> {
    let key = |r: &Ring| r.iter().map(|q| (q[0].to_bits(), q[1].to_bits())).collect::<Vec<_>>();
    let mut out: Vec<Vec<Ring>> = p
        .iter()
        .map(|poly| {
            let mut rings: Vec<Ring> = poly.iter().map(rotated).collect();
            if rings.len() > 1 {
                rings[1..].sort_by_key(key);
            }
            rings
        })
        .collect();
    out.sort_by_key(|poly| poly.first().map(key));
    out
}

/// Polygons with their holes sorted, and sorted, each ring as it is.
fn sorted(p: &[Vec<Ring>]) -> Vec<Vec<Ring>> {
    let key = |r: &Ring| r.iter().map(|q| (q[0].to_bits(), q[1].to_bits())).collect::<Vec<_>>();
    let mut out: Vec<Vec<Ring>> = p
        .iter()
        .map(|poly| {
            let mut rings = poly.clone();
            if rings.len() > 1 {
                rings[1..].sort_by_key(key);
            }
            rings
        })
        .collect();
    out.sort_by_key(|poly| poly.first().map(key));
    out
}

fn shape(g: &Geometry) -> &'static str {
    match g {
        Geometry::Point(_) => "point",
        Geometry::Line(_) => "line",
        Geometry::Polygons(_) => "area",
        Geometry::Other => "other",
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let pbf = PathBuf::from(args.next().context("expected an extract")?);
    let dir = PathBuf::from(args.next().context("expected a work directory")?);
    let list: usize = match (args.next().as_deref(), args.next()) {
        (Some("--list"), Some(n)) => n.parse()?,
        _ => 5,
    };
    std::fs::create_dir_all(&dir)?;
    let t = std::time::Instant::now();
    let lines = map_areas::extract(&pbf, &dir)?;
    let osmium = map_areas::read_features(&lines)?;
    let t_osmium = t.elapsed();
    let t = std::time::Instant::now();
    let (rust, stats) = map_areas::read_extract(&pbf)?;
    let t_rust = t.elapsed();
    eprintln!(
        "osmium {t_osmium:.1?} ({} features), rust {t_rust:.1?} ({} features); {stats:?}",
        osmium.len(),
        rust.len()
    );
    let key = |f: &Feature| (f.kind.map(|k| k as u8), f.id, shape(&f.geometry));
    let by_key = |fs: &[Feature]| -> HashMap<_, usize> { fs.iter().enumerate().map(|(i, f)| (key(f), i)).collect() };
    let (a, b) = (by_key(&osmium), by_key(&rust));
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut examples: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut note = |class: String, f: &Feature| {
        *counts.entry(class.clone()).or_default() += 1;
        let e = examples.entry(class).or_default();
        if e.len() < list {
            let kind = match f.kind {
                Some(Ty::Node) => "n",
                Some(Ty::Way) => "w",
                Some(Ty::Relation) => "r",
                None => "?",
            };
            e.push(format!("{kind}{}", f.id.unwrap_or(0)));
        }
    };
    for (k, &i) in &a {
        let f = &osmium[i];
        let kind = match f.kind {
            Some(Ty::Node) => "node",
            Some(Ty::Way) => "way",
            Some(Ty::Relation) => "relation",
            None => "none",
        };
        let what = format!("{kind} {}", k.2);
        let Some(&j) = b.get(k) else {
            // osmium writes the members it pulled in too; those the
            // areas read are the ones the filter matched.
            // A park's point adds nothing; only its polygons count.
            // Nor does a relation count as a place.
            let read = (f.tags.place() && f.kind != Some(Ty::Relation)) || (f.tags.park() && matches!(f.geometry, Geometry::Polygons(_)));
            let class = if read { "osmium only" } else { "osmium only, read as nothing" };
            note(format!("{what}: {class}"), f);
            continue;
        };
        let g = &rust[j];
        if g.tags != f.tags {
            note(format!("{what}: tags differ"), f);
        }
        let class = match (&f.geometry, &g.geometry) {
            (x, y) if x == y => "same",
            (Geometry::Polygons(x), Geometry::Polygons(y)) if sorted(x) == sorted(y) => "same rings, polygons or holes in another order",
            (Geometry::Polygons(x), Geometry::Polygons(y)) if normal(x) == normal(y) => "same shape, some rings starting elsewhere",
            _ => "different",
        };
        if class != "same" && std::env::var_os("AREAS_DUMP").is_some() {
            for (side, x) in [("osmium", &f.geometry), ("rust", &g.geometry)] {
                if let Geometry::Polygons(ps) = x {
                    for p in ps {
                        eprintln!(
                            "{what} {:?} {side}: rings {:?} starting {:?}",
                            f.id,
                            p.iter().map(Vec::len).collect::<Vec<_>>(),
                            p.iter().map(|r| r[0]).collect::<Vec<_>>()
                        );
                    }
                }
            }
        }
        note(format!("{what}: {class}"), f);
    }
    for (k, &j) in &b {
        if !a.contains_key(k) {
            let g = &rust[j];
            note(format!("{:?} {}: rust only", g.kind, k.2), g);
        }
    }
    for (class, n) in &counts {
        println!("{n:>8}  {class}  e.g. {}", examples[class].join(" "));
    }
    Ok(())
}
