//! Conservative name inheritance from bridge outlines, never adjacent decks.
use crate::tags::{self, Tags};
use anyhow::{Context, Result};
use sidewinder_core::geo::{to_deg, unwrap_longitude};
use sidewinder_osm::pbf::{self, Block, Pbf, Ty};
use std::collections::HashMap;

type Layer = Option<i32>;
type Ring = (bool, Vec<i64>); // inner, node ids
struct Outline {
    name: String,
    layer: Layer,
    rings: Vec<Ring>,
}
struct Relation {
    name: String,
    layer: Layer,
    members: Vec<(bool, i64)>,
}

fn layer(t: &(impl Tags + ?Sized)) -> Option<Layer> {
    match t.tag("layer") {
        None => Some(None),
        Some(v) => v.trim().parse().ok().map(Some),
    }
}

#[derive(Default)]
pub(crate) struct Collector {
    outlines: Vec<Outline>,
    relations: Vec<Relation>,
    candidates: HashMap<i64, Layer>,
    /// Each block with ways: its place in the file, and its lowest and
    /// highest way id.
    blocks: Vec<(usize, i64, i64)>,
}
impl Collector {
    pub fn candidate(&mut self, id: i64, t: &[(&str, &str)]) {
        if t.tag("bridge") == Some("yes")
            && tags::street_name(t).is_empty()
            && t.tag("tunnel").is_none_or(|v| v == "no")
            && t.tag("location").is_none_or(|v| !matches!(v, "underground" | "underwater"))
            && let Some(layer) = layer(t)
        {
            self.candidates.insert(id, layer);
        }
    }

    pub fn read(&mut self, block: &Block, seq: usize) -> Result<()> {
        let mut ids: Option<(i64, i64)> = None;
        let bridge = |t: &Result<(&str, &str)>| matches!(t, Ok(("man_made", "bridge")));
        block.ways(|w| {
            ids = Some(ids.map_or((w.id, w.id), |(lo, hi)| (lo.min(w.id), hi.max(w.id))));
            if !block.tags(w.tags).any(|t| bridge(&t)) {
                return Ok(());
            }
            let t: Vec<_> = block.tags(w.tags).collect::<Result<_>>().with_context(|| format!("way {}", w.id))?;
            let t = t.as_slice();
            let name = tags::street_name(t);
            let ns = pbf::refs(w.refs)?;
            if !name.is_empty()
                && ns.len() >= 4
                && ns.first() == ns.last()
                && let Some(layer) = layer(t)
            {
                self.outlines.push(Outline {
                    name: name.into(),
                    layer,
                    rings: vec![(false, ns)],
                });
            }
            Ok(())
        })?;
        block.relations(|r| {
            if !block.tags(r.tags).any(|t| bridge(&t)) {
                return Ok(());
            }
            let t: Vec<_> = block.tags(r.tags).collect::<Result<_>>().with_context(|| format!("relation {}", r.id))?;
            let t = t.as_slice();
            let name = tags::street_name(t);
            if name.is_empty() || t.tag("type") != Some("multipolygon") {
                return Ok(());
            }
            let mut members = Some(Vec::new());
            for m in r.members() {
                let m = m?;
                // Anything but a way that's outer or inner (or has no
                // role, or one that isn't a string) and it isn't drawn.
                let ring = match (m.kind, block.strings.try_get(m.role)) {
                    (Ty::Way, Some("outer" | "")) => Some((false, m.id)),
                    (Ty::Way, Some("inner")) => Some((true, m.id)),
                    _ => None,
                };
                match (ring, members.as_mut()) {
                    (Some(ring), Some(v)) => v.push(ring),
                    _ => members = None,
                }
            }
            if let (Some(layer), Some(members)) = (layer(t), members) {
                self.relations.push(Relation {
                    name: name.into(),
                    layer,
                    members,
                });
            }
            Ok(())
        })?;
        if let Some((lo, hi)) = ids {
            self.blocks.push((seq, lo, hi));
        }
        Ok(())
    }

    pub fn append(&mut self, other: Self) {
        self.outlines.extend(other.outlines);
        self.relations.extend(other.relations);
        self.candidates.extend(other.candidates);
        self.blocks.extend(other.blocks);
    }

    /// Only reread blocks which may hold members of named multipolygons.
    pub fn members(&mut self, pbf: &Pbf) -> Result<()> {
        let mut ids: Vec<_> = self.relations.iter().flat_map(|r| r.members.iter().map(|m| m.1)).collect();
        ids.sort_unstable();
        ids.dedup();
        let mut ways = HashMap::new();
        let wanted: Vec<usize> = self
            .blocks
            .iter()
            .filter(|&&(_, lo, hi)| ids.get(ids.partition_point(|&id| id < lo)).is_some_and(|&id| id <= hi))
            .map(|b| b.0)
            .collect();
        for seq in wanted {
            pbf.with_block(seq, |block| {
                block.ways(|w| {
                    if ids.binary_search(&w.id).is_ok() {
                        ways.insert(w.id, pbf::refs(w.refs)?);
                    }
                    Ok(())
                })
            })?;
        }
        for r in self.relations.drain(..) {
            let parts: Option<Vec<_>> = r.members.iter().map(|&(inner, id)| Some((inner, ways.get(&id)?.clone()))).collect();
            if let Some(rings) = parts.and_then(join_rings) {
                self.outlines.push(Outline {
                    name: r.name,
                    layer: r.layer,
                    rings,
                });
            }
        }
        self.blocks.clear();
        Ok(())
    }

    pub fn node_ids(&self) -> Vec<i64> {
        let mut ids: Vec<_> = self.outlines.iter().flat_map(|o| o.rings.iter().flat_map(|r| r.1.iter().copied())).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    pub fn finish(self, ids: &[i64], coords: &[[i32; 2]]) -> Index {
        let mut out = Index {
            polygons: Vec::new(),
            grid: HashMap::new(),
            candidates: self.candidates,
        };
        for o in self.outlines {
            let rings: Option<Vec<_>> = o
                .rings
                .iter()
                .map(|(inner, ns)| {
                    Some((
                        *inner,
                        ns.iter()
                            .map(|id| {
                                let p = coords[ids.binary_search(id).ok()?];
                                (p[0] != i32::MIN).then(|| p.map(to_deg))
                            })
                            .collect::<Option<Vec<_>>>()?,
                    ))
                })
                .collect();
            let Some(mut rings) = rings else { continue };
            let Some(anchor) = rings.first().and_then(|r| r.1.first()).map(|p| p[0]) else {
                continue;
            };
            let mut bbox = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
            for (_, ring) in &mut rings {
                for p in ring {
                    p[0] = unwrap_longitude(anchor, p[0]);
                    bbox[0] = bbox[0].min(p[0]);
                    bbox[1] = bbox[1].min(p[1]);
                    bbox[2] = bbox[2].max(p[0]);
                    bbox[3] = bbox[3].max(p[1]);
                }
            }
            let (lo, hi) = (cell([bbox[0], bbox[1]]), cell([bbox[2], bbox[3]]));
            // Invalid continent-sized bridge outlines are not name evidence.
            if (hi.0 - lo.0 + 1) * (hi.1 - lo.1 + 1) > 10_000 {
                continue;
            }
            let i = out.polygons.len();
            out.polygons.push(Polygon {
                name: o.name,
                layer: o.layer,
                rings,
                anchor,
            });
            for x in lo.0..=hi.0 {
                for y in lo.1..=hi.1 {
                    out.grid.entry((x.rem_euclid(36_000), y)).or_default().push(i);
                }
            }
        }
        out
    }
}

fn join_rings(mut parts: Vec<Ring>) -> Option<Vec<Ring>> {
    let mut rings = Vec::new();
    while let Some((inner, mut ns)) = parts.pop() {
        if ns.len() < 2 {
            return None;
        }
        while ns.first() != ns.last() {
            let end = ns.last()?;
            let choices: Vec<_> = parts
                .iter()
                .enumerate()
                .filter(|(_, (role, p))| *role == inner && (p.first() == Some(end) || p.last() == Some(end)))
                .map(|(i, _)| i)
                .collect();
            if choices.len() != 1 {
                return None;
            }
            let (_, mut next) = parts.swap_remove(choices[0]);
            if next.first() != Some(end) {
                next.reverse();
            }
            ns.extend_from_slice(&next[1..]);
        }
        if ns.len() < 4 {
            return None;
        }
        rings.push((inner, ns));
    }
    rings.iter().any(|r| !r.0).then_some(rings)
}

struct Polygon {
    name: String,
    layer: Layer,
    rings: Vec<(bool, Vec<[f64; 2]>)>,
    anchor: f64,
}
pub(crate) struct Index {
    polygons: Vec<Polygon>,
    grid: HashMap<(i64, i64), Vec<usize>>,
    candidates: HashMap<i64, Layer>,
}
fn cell(p: [f64; 2]) -> (i64, i64) {
    ((p[0] * 100.0).floor() as i64, (p[1] * 100.0).floor() as i64)
}
fn cross(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}
fn touches(a: [f64; 2], b: [f64; 2], c: [f64; 2], d: [f64; 2]) -> bool {
    (0..2).all(|i| a[i].min(b[i]) <= c[i].max(d[i]) && c[i].min(d[i]) <= a[i].max(b[i]))
        && cross(a, b, c) * cross(a, b, d) <= 0.0
        && cross(c, d, a) * cross(c, d, b) <= 0.0
}
impl Polygon {
    fn inside(&self, p: [f64; 2]) -> bool {
        let mut count = 0i32;
        for (inner, ring) in &self.rings {
            let mut inside = false;
            for e in ring.windows(2) {
                let (a, b) = (e[0], e[1]);
                if touches(a, b, p, p) {
                    return false;
                }
                if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < a[0] + (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) {
                    inside = !inside;
                }
            }
            if inside {
                count += if *inner { -1 } else { 1 };
            }
        }
        count > 0
    }
    fn contains(&self, points: &[[f64; 2]]) -> bool {
        let points: Vec<_> = points.iter().map(|p| [unwrap_longitude(self.anchor, p[0]), p[1]]).collect();
        points.iter().all(|&p| self.inside(p))
            && points
                .windows(2)
                .all(|s| self.rings.iter().all(|(_, ring)| ring.windows(2).all(|e| !touches(s[0], s[1], e[0], e[1]))))
    }
}
impl Index {
    pub fn candidate(&self, id: i64) -> bool {
        self.candidates.contains_key(&id)
    }
    pub fn name(&self, id: i64, points: &[[f64; 2]]) -> Option<&str> {
        let layer = self.candidates.get(&id)?;
        if points.len() < 2 {
            return None;
        }
        let (x, y) = cell(points[0]);
        let mut name = None;
        for &i in self.grid.get(&(x.rem_euclid(36_000), y))? {
            let p = &self.polygons[i];
            if layer.zip(p.layer).is_some_and(|(a, b)| a != b) || !p.contains(points) {
                continue;
            }
            if name.is_some_and(|n| n != p.name) {
                return None;
            }
            name = Some(p.name.as_str());
        }
        name
    }
}
