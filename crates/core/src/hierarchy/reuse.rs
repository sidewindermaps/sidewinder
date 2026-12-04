//! Reusing a region's junction order between its daily builds (#87, 7f;
//! design notes 2.9).
//!
//! Ordering is most of the hierarchy's build (North America: 44 of its 47
//! minutes on the builder), and a day's map differs from the last by a
//! fraction of a percent. So a build keeps its order beside the region's
//! other build state, keyed by each junction's OSM node id (junction ids
//! follow a Hilbert curve and shift whenever a junction comes or goes; OSM
//! ids don't), with the elimination tree it made, and the next build starts
//! from it. The tree says which junctions the order keeps apart: two
//! junctions neither of which is the other's ancestor lie in different
//! cells, below a separator (their lowest common ancestor's).
//!
//! - A junction the saved order knows keeps its place relative to the other
//!   known junctions. One that's gone drops out.
//! - New junctions are split into connected pieces by the stretches between
//!   them, each piece ordered as a fresh order orders a cell (nested
//!   dissection, minimum degree in leaves). A piece whose known neighbours
//!   all lie on one path to the root (a new dead end, a street split in two,
//!   a branch within a cell) goes just below the lowest of them:
//!   contracting it first joins only those neighbours, which the hierarchy
//!   mostly joined already. A piece that connects two cells (a new way
//!   across a separator) goes just below their lowest common ancestor,
//!   joining that separator: placed lower, contracting it would join the two
//!   cells and hang one's whole subtree below the other's, deepening the
//!   tree (Missouri, six days of changes: 64% deeper). A piece touching
//!   no known junction goes first; one joining two of the saved order's
//!   separate trees goes last.
//! - A stretch between two known junctions that the tree keeps apart (a new
//!   one across a separator, or two stretches merged where a junction went)
//!   would do the same, so the end with fewer stretches moves up to just
//!   below their lowest common ancestor.
//!
//! Any order gives an exact hierarchy: what reuse risks is a worse one (more
//! arcs, a deeper tree: bigger files, slower customizing and queries). So
//! the reused order is contracted and measured, and a fresh order is made
//! instead when its arcs a junction or its tree depth are more than
//! `Rules::tolerance` over the last fresh order's (recorded with the saved
//! order, and carried while it's reused), when the last fresh order is
//! `Rules::max_age_days` old, when more than `Rules::max_new_share` of the
//! junctions are new (checked before anything is placed), when the saved
//! order is missing, unreadable, made with other parameters or by another
//! version of the ordering code (`ORDER_VERSION`), or when placing or
//! contracting it fails for any reason: a reuse that goes wrong costs a
//! fresh order, never the build.

use super::{Hierarchy, Junctions, OrderParams, junction_hierarchy, junction_order, order};
use crate::graph::NONE;
use anyhow::{Context, Result, ensure};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
use std::time::Instant;

/// The saved order's file: the junctions' OSM ids in rank order, each
/// rank's parent in the elimination tree, and a meta.
pub const MAGIC: &[u8; 8] = b"SWORD004";
/// Bump when a section changes shape or meaning; a reader refuses another.
pub const FORMAT: u32 = 4;
/// The ordering code's own version: bump it by hand whenever `order.rs` or
/// this module change which order they make (a cut, a leaf's rule, how new
/// junctions are placed). A saved order made by another is never reused:
/// the next build orders afresh with the new code.
pub const ORDER_VERSION: u32 = 1;

/// When a saved order is reused and when a fresh one is made.
#[derive(Clone, Copy, Debug)]
pub struct Rules {
    /// A fresh order at least this often: days between the map the last
    /// fresh order was made for and this one.
    pub max_age_days: f64,
    /// A fresh order when more of the junctions than this are new.
    pub max_new_share: f64,
    /// A fresh order when the reused one's arcs a junction or its tree depth
    /// are more than this share over the last fresh order's.
    pub tolerance: f64,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            max_age_days: 7.0,
            max_new_share: 0.02,
            tolerance: 0.05,
        }
    }
}

/// What an order makes: the hierarchy's size and its tree's depth.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Quality {
    pub junctions: u64,
    pub arcs: u64,
    /// The elimination tree's depth: the most junctions on a path to a root.
    pub depth: u32,
    pub depth_mean: f64,
}

impl Quality {
    pub fn of(h: &Hierarchy) -> Quality {
        let (depth, depth_mean) = h.depth();
        Quality {
            junctions: h.n_states() as u64,
            arcs: h.n_arcs() as u64,
            depth,
            depth_mean,
        }
    }
    pub fn arcs_per_junction(&self) -> f64 {
        self.arcs as f64 / self.junctions.max(1) as f64
    }
}

/// The last fresh order: what it made, and when its map was built.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fresh {
    /// The map's `built_at_unix`.
    pub built_at: i64,
    pub quality: Quality,
    /// The `sidewinder` that made it.
    pub version: String,
}

/// A saved order, read back.
pub struct Saved {
    /// The OSM node id of each rank's junction.
    pub osm: Vec<i64>,
    /// Each rank's parent rank in the order's elimination tree (`NONE`: a root).
    pub parent: Vec<u32>,
    /// The order's parameters: a saved order is reused only with the same.
    pub leaf: usize,
    pub balance: f64,
    /// The last fresh order this one descends from.
    pub fresh: Fresh,
    /// Builds since that fresh order (0: this is it).
    pub reuses: u32,
    /// The ordering code that made it (`ORDER_VERSION`; 0 if unsaid).
    pub order_version: u32,
}

/// FNV-1a over the ids and the parents: a saved order that doesn't hash to
/// its meta's was damaged, and isn't reused.
fn hash(ids: &[i64], parent: &[u32]) -> String {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for word in ids.iter().map(|&id| id as u64).chain(parent.iter().map(|&p| u64::from(p))) {
        h = (h ^ word).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Reads a saved order, checking its format, its sizes, its tree and its hash.
pub fn read(path: &Path) -> Result<Saved> {
    let secs = crate::sections::MappedSections::open(path, MAGIC)?;
    let meta: serde_json::Value = serde_json::from_slice(secs.get("meta").context("no meta")?).context("its meta")?;
    ensure!(meta["format"] == FORMAT, "order format {}, not {FORMAT}", meta["format"]);
    let ids = secs.get("osm").context("no osm ids")?;
    let parents = secs.get("parent").context("no tree")?;
    ensure!(
        ids.len() % 8 == 0 && parents.len() % 4 == 0,
        "sections of {} and {} bytes",
        ids.len(),
        parents.len()
    );
    let osm: Vec<i64> = ids.par_chunks_exact(8).map(|b| i64::from_le_bytes(b.try_into().unwrap())).collect();
    let parent: Vec<u32> = parents.par_chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
    ensure!(
        meta["junctions"] == osm.len() && parent.len() == osm.len(),
        "{} ids and {} parents for {} junctions",
        osm.len(),
        parent.len(),
        meta["junctions"]
    );
    ensure!(meta["hash"] == hash(&osm, &parent), "its contents don't match their hash");
    // A parent is above its child: what the tree's walks rely on.
    ensure!(
        parent
            .par_iter()
            .enumerate()
            .all(|(r, &p)| p == NONE || (p as usize > r && (p as usize) < parent.len())),
        "a parent below its child"
    );
    let fresh: Fresh = serde_json::from_value(meta["fresh"].clone()).context("its fresh order's record")?;
    Ok(Saved {
        osm,
        parent,
        leaf: meta["leaf"].as_u64().context("no leaf")? as usize,
        balance: meta["balance"].as_f64().context("no balance")?,
        fresh,
        reuses: meta["reuses"].as_u64().context("no reuses")? as u32,
        order_version: meta["order_version"].as_u64().unwrap_or(0) as u32,
    })
}

/// The saved order a build starts from, or why it starts fresh: `force`
/// (asked for a fresh one), no file, or one that can't be read.
pub fn load(path: Option<&Path>, force: bool) -> Result<Saved, String> {
    let path = match path {
        None => return Err("no saved order".into()),
        Some(_) if force => return Err("a fresh order asked for".into()),
        Some(p) if !p.exists() => return Err(format!("no saved order at {}", p.display())),
        Some(p) => p,
    };
    read(path).map_err(|e| format!("saved order unreadable ({e:#})"))
}

/// Writes the order a build used (`order[h]`, the junction of rank `h`) as
/// the junctions' OSM ids, with the elimination tree it made (`h`'s parent,
/// `Hierarchy::parent`), its parameters and its fresh order's record;
/// replaces any saved order only once the new one is whole. Returns its
/// size in bytes.
pub fn write(path: &Path, osm: &[i64], order: &[u32], parent: &[u32], p: &OrderParams, fresh: &Fresh, reuses: u32) -> Result<u64> {
    ensure!(
        order.len() == parent.len(),
        "an order of {} junctions and a tree of {}",
        order.len(),
        parent.len()
    );
    let ids: Vec<i64> = order.par_iter().map(|&v| osm[v as usize]).collect();
    let meta = json!({
        "format": FORMAT,
        "junctions": ids.len(),
        "hash": hash(&ids, parent),
        "leaf": p.leaf,
        "balance": p.balance,
        "fresh": fresh,
        "reuses": reuses,
        "order_version": ORDER_VERSION,
        "version": env!("CARGO_PKG_VERSION"),
    });
    let meta = serde_json::to_vec(&meta)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".partial");
    let tmp = std::path::PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let secs: [(&str, &[u8]); 3] = [("osm", bytemuck::cast_slice(&ids)), ("parent", bytemuck::cast_slice(parent)), ("meta", &meta)];
    let size = crate::sections::write(&tmp, MAGIC, &secs)?;
    std::fs::rename(&tmp, path).with_context(|| format!("moving {} into place", path.display()))?;
    Ok(size)
}

/// The saved order's elimination tree, by rank: who is whose ancestor (by
/// the tree's entry and exit times) and lowest common ancestors.
struct Tree<'a> {
    parent: &'a [u32],
    enter: Vec<u32>,
    exit: Vec<u32>,
}

impl<'a> Tree<'a> {
    fn new(parent: &'a [u32]) -> Tree<'a> {
        let n = parent.len();
        // Children by parent (CSR), then a walk from each root.
        let mut first = vec![0u32; n + 1];
        for &p in parent {
            if p != NONE {
                first[p as usize + 1] += 1;
            }
        }
        for i in 0..n {
            first[i + 1] += first[i];
        }
        let mut at = first.clone();
        let mut child = vec![0u32; first[n] as usize];
        for (r, &p) in parent.iter().enumerate() {
            if p != NONE {
                child[at[p as usize] as usize] = r as u32;
                at[p as usize] += 1;
            }
        }
        drop(at);
        let (mut enter, mut exit) = (vec![0u32; n], vec![0u32; n]);
        let mut clock = 0u32;
        let mut stack: Vec<(u32, u32)> = Vec::new();
        for root in (0..n as u32).filter(|&r| parent[r as usize] == NONE) {
            enter[root as usize] = clock;
            clock += 1;
            stack.push((root, first[root as usize]));
            while let Some(top) = stack.last_mut() {
                let x = top.0;
                if top.1 < first[x as usize + 1] {
                    let c = child[top.1 as usize];
                    top.1 += 1;
                    enter[c as usize] = clock;
                    clock += 1;
                    stack.push((c, first[c as usize]));
                } else {
                    exit[x as usize] = clock;
                    clock += 1;
                    stack.pop();
                }
            }
        }
        Tree { parent, enter, exit }
    }

    /// Whether rank `a` is `b` or one of its ancestors.
    fn holds(&self, a: u32, b: u32) -> bool {
        self.enter[a as usize] <= self.enter[b as usize] && self.exit[b as usize] <= self.exit[a as usize]
    }

    /// Whether one of two ranks is the other's ancestor.
    fn related(&self, a: u32, b: u32) -> bool {
        self.holds(a, b) || self.holds(b, a)
    }

    /// The lowest common ancestor of two ranks, `NONE` in different trees.
    fn meet(&self, mut a: u32, mut b: u32) -> u32 {
        while a != b {
            // A parent is always above its child: climb the lower.
            let low = if a < b { &mut a } else { &mut b };
            *low = self.parent[*low as usize];
            if *low == NONE {
                return NONE;
            }
        }
        a
    }
}

/// A saved order mapped onto a map's junctions.
pub struct Placed {
    /// The junctions in the order they're contracted.
    pub order: Vec<u32>,
    /// Junctions the saved order knew, and new ones.
    pub known: usize,
    pub new: usize,
    /// Saved junctions this map no longer has.
    pub dropped: usize,
    /// The connected pieces the new junctions make, and how many of them
    /// join cells the saved tree keeps apart.
    pub pieces: usize,
    pub joining: usize,
    /// Known junctions moved up to the separator a new stretch crosses.
    pub moved: usize,
}

/// Each junction's saved rank (`NONE` where it's new), by OSM id, and how
/// many the saved order knows: cheap, so a mostly new map is refused before
/// anything is placed. Where an id repeats, its lowest junction takes the
/// saved place and the others are new.
pub struct Matched {
    pub rank: Vec<u32>,
    pub known: usize,
}

/// Matches the junctions of a map, whose OSM ids are `osm` (one a junction:
/// `n`), with the saved order's.
pub fn matched(n: usize, osm: &[i64], saved: &Saved) -> Result<Matched> {
    ensure!(osm.len() == n, "{} OSM ids for {n} junctions", osm.len());
    // Both lists by id (then by rank, or by junction), merged.
    let mut old: Vec<(i64, u32)> = saved.osm.par_iter().enumerate().map(|(r, &id)| (id, r as u32)).collect();
    old.par_sort_unstable();
    let mut now: Vec<(i64, u32)> = osm.par_iter().enumerate().map(|(v, &id)| (id, v as u32)).collect();
    now.par_sort_unstable();
    let mut rank = vec![NONE; n];
    let (mut at, mut known, mut last) = (0, 0, None);
    for &(id, v) in &now {
        if last == Some(id) {
            continue;
        }
        last = Some(id);
        while at < old.len() && old[at].0 < id {
            at += 1;
        }
        if at < old.len() && old[at].0 == id {
            rank[v as usize] = old[at].1;
            known += 1;
        }
    }
    Ok(Matched { rank, known })
}

/// The saved order on the junctions of `j`, matched by `matched`, by the
/// module's rules. Refuses, rather than panics, on inputs that don't fit.
pub fn place(j: &Junctions, m: Matched, saved: &Saved, p: &OrderParams) -> Result<Placed> {
    let n = j.n_junctions();
    let ranks = saved.osm.len();
    let Matched { rank, known } = m;
    ensure!(rank.len() == n, "{} matched junctions for {n}", rank.len());
    ensure!(
        saved.parent.len() == ranks && rank.iter().all(|&r| r == NONE || (r as usize) < ranks),
        "a saved rank out of range"
    );
    let tree = Tree::new(&saved.parent);
    // Each place to go: just below a saved rank (`ranks`: after them all),
    // for a piece of new junctions (0) or a known junction moved (1).
    let mut slots: Vec<(u32, u8, u32)> = Vec::new();
    // Stretches between known junctions the tree keeps apart: the end with
    // fewer stretches (then the lower) goes up to below where they meet; a
    // junction that must go up for two goes to the higher place.
    let mut lift = vec![NONE; n];
    let degree = |v: u32| j.out_arcs(v).len();
    let crossing: Vec<(u32, u32)> = (0..j.n_stretches())
        .into_par_iter()
        .filter_map(|e| {
            let (a, b) = (j.edge_from[e], j.edge_to[e]);
            let (ra, rb) = (rank[a as usize], rank[b as usize]);
            (ra != NONE && rb != NONE && !tree.related(ra, rb)).then_some((a, b))
        })
        .collect();
    for &(a, b) in &crossing {
        let (ra, rb) = (rank[a as usize], rank[b as usize]);
        let meet = tree.meet(ra, rb);
        let up = if (degree(a), ra) <= (degree(b), rb) { a } else { b };
        let to = if meet == NONE { ranks as u32 } else { meet };
        // Already going higher for another stretch (NONE is unset).
        if lift[up as usize] == NONE || lift[up as usize] < to {
            lift[up as usize] = to;
        }
    }
    let mut moved = 0;
    for (v, &to) in lift.iter().enumerate() {
        if to != NONE {
            slots.push((to, 1, v as u32));
            moved += 1;
        }
    }
    let new: Vec<u32> = (0..n as u32).filter(|&v| rank[v as usize] == NONE).collect();
    let pieces = order::junction_pieces(j, new, p);
    // Each piece's place, from the saved ranks of the junctions next to it.
    let places: Vec<(u32, bool)> = pieces
        .par_iter()
        .map(|piece| {
            let mut next: Vec<u32> = piece
                .iter()
                .flat_map(|&v| j.out_arcs(v).iter().map(|&d| rank[j.head(d) as usize]))
                .filter(|&r| r != NONE)
                .collect();
            next.sort_unstable();
            next.dedup();
            let Some(&lowest) = next.first() else {
                return (0, false);
            };
            if next.iter().all(|&r| tree.holds(r, lowest)) {
                return (lowest, false);
            }
            let meet = next.iter().fold(lowest, |m, &r| if m == NONE { NONE } else { tree.meet(m, r) });
            (if meet == NONE { ranks as u32 } else { meet }, true)
        })
        .collect();
    let joining = places.iter().filter(|x| x.1).count();
    slots.extend(places.iter().enumerate().map(|(i, &(r, _))| (r, 0, i as u32)));
    slots.par_sort_unstable();
    let mut by_rank = vec![NONE; ranks];
    for (v, &r) in rank.iter().enumerate() {
        if r != NONE && lift[v] == NONE {
            by_rank[r as usize] = v as u32;
        }
    }
    let mut out = Vec::with_capacity(n);
    let mut next = slots.iter().peekable();
    let emit = |out: &mut Vec<u32>, kind: u8, i: u32| {
        if kind == 0 {
            out.extend_from_slice(&pieces[i as usize]);
        } else {
            out.push(i);
        }
    };
    for (r, &v) in by_rank.iter().enumerate() {
        while let Some(&&(below, kind, i)) = next.peek() {
            if below as usize != r {
                break;
            }
            emit(&mut out, kind, i);
            next.next();
        }
        if v != NONE {
            out.push(v);
        }
    }
    // After every saved rank.
    for &(_, kind, i) in next {
        emit(&mut out, kind, i);
    }
    ensure!(out.len() == n, "placed {} junctions of {n}", out.len());
    Ok(Placed {
        order: out,
        known,
        new: n - known,
        dropped: ranks.saturating_sub(known),
        pieces: pieces.len(),
        joining,
        moved,
    })
}

/// A map's hierarchy and the order it was made on, and how that order came.
pub struct Ordered {
    pub hierarchy: Hierarchy,
    /// The junctions in the order they're contracted: what to save.
    pub order: Vec<u32>,
    /// The fresh order to record with it: this one's, or the reused one's.
    pub fresh: Fresh,
    /// Builds since `fresh` (0: this order is fresh).
    pub reuses: u32,
    /// Whether the saved order was reused.
    pub reused: bool,
    /// Seconds ordering: placing a saved order, measuring it, and any fresh
    /// order after it, contraction included where a reused one was tried.
    pub order_s: f64,
    /// Seconds contracting the order kept.
    pub contract_s: f64,
    /// What happened, for the build's log and summary.
    pub report: serde_json::Value,
}

/// The hierarchy on a saved order where the rules allow it, else on a fresh
/// order (`junction_order`); `saved` is `load`'s. `built_at` is the map's
/// `built_at_unix`: an order is reused only on a map whose time is known.
pub fn ordered(j: &Junctions, osm: &[i64], built_at: Option<i64>, saved: Result<Saved, String>, rules: &Rules, p: &OrderParams) -> Result<Ordered> {
    let t = Instant::now();
    let (reason, tried) = match saved {
        Err(reason) => (reason, serde_json::Value::Null),
        Ok(s) => match reuse(j, osm, built_at, &s, rules, p) {
            Ok(o) => return Ok(o),
            Err((reason, tried)) => (reason, tried),
        },
    };
    let tried_s = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let order = junction_order(j, p);
    let fresh_s = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let hierarchy = junction_hierarchy(j, &order)?;
    let contract_s = t.elapsed().as_secs_f64();
    let quality = Quality::of(&hierarchy);
    let fresh = Fresh {
        built_at: built_at.unwrap_or(0),
        quality,
        version: env!("CARGO_PKG_VERSION").into(),
    };
    let report = json!({
        "reused": false,
        "reason": reason,
        "tried": tried,
        "quality": quality,
        "seconds": {"tried": tried_s, "fresh": fresh_s},
    });
    Ok(Ordered {
        hierarchy,
        order,
        fresh,
        reuses: 0,
        reused: false,
        order_s: tried_s + fresh_s,
        contract_s,
        report,
    })
}

type Refused = (String, serde_json::Value);

/// The hierarchy on the saved order, or why not (and what was measured).
/// Anything that goes wrong on the way is a refusal: the build orders
/// afresh, as it does without a saved order.
fn reuse(j: &Junctions, osm: &[i64], built_at: Option<i64>, s: &Saved, rules: &Rules, p: &OrderParams) -> Result<Ordered, Refused> {
    let refuse = |reason: String| Err((reason, serde_json::Value::Null));
    let failed = |e: anyhow::Error, tried: serde_json::Value| Err((format!("reusing the saved order failed ({e:#})"), tried));
    if s.order_version != ORDER_VERSION {
        return refuse(format!("saved by ordering code version {}, this is {ORDER_VERSION}", s.order_version));
    }
    if s.leaf != p.leaf || s.balance != p.balance {
        return refuse(format!(
            "saved with leaf {} and balance {}, not {} and {}",
            s.leaf, s.balance, p.leaf, p.balance
        ));
    }
    let Some(built_at) = built_at.filter(|_| s.fresh.built_at > 0) else {
        return refuse("the map's build time isn't known".into());
    };
    let age = (built_at - s.fresh.built_at) as f64 / 86400.0;
    if age < 0.0 {
        return refuse(format!("the fresh order's map is {:.1} days newer than this one", -age));
    }
    if age >= rules.max_age_days {
        return refuse(format!("the fresh order is {age:.1} days old (a fresh one every {} days)", rules.max_age_days));
    }
    let t = Instant::now();
    let n = j.n_junctions();
    let m = match matched(n, osm, s) {
        Ok(m) => m,
        Err(e) => return failed(e, serde_json::Value::Null),
    };
    // Before placing anything: a mostly new map goes fresh at once.
    let new = n - m.known;
    let new_share = new as f64 / n.max(1) as f64;
    let mut tried = json!({
        "age_days": age,
        "reuses": s.reuses + 1,
        "known": m.known,
        "new": new,
        "dropped": s.osm.len().saturating_sub(m.known),
        "new_share": new_share,
        "fresh": s.fresh,
    });
    if new_share > rules.max_new_share {
        let reason = format!(
            "{:.2}% of the junctions are new (a fresh order over {}%)",
            new_share * 100.0,
            rules.max_new_share * 100.0
        );
        return Err((reason, tried));
    }
    let placed = match place(j, m, s, p) {
        Ok(placed) => placed,
        Err(e) => return failed(e, tried),
    };
    let place_s = t.elapsed().as_secs_f64();
    tried["new_pieces"] = json!(placed.pieces);
    tried["joining_pieces"] = json!(placed.joining);
    tried["moved"] = json!(placed.moved);
    tried["seconds"] = json!({"place": place_s});
    let t = Instant::now();
    let hierarchy = match junction_hierarchy(j, &placed.order) {
        Ok(h) => h,
        Err(e) => return failed(e, tried),
    };
    let contract_s = t.elapsed().as_secs_f64();
    let quality = Quality::of(&hierarchy);
    let arcs = quality.arcs_per_junction() / s.fresh.quality.arcs_per_junction() - 1.0;
    let depth = f64::from(quality.depth) / f64::from(s.fresh.quality.depth.max(1)) - 1.0;
    tried["quality"] = json!(quality);
    tried["over_fresh"] = json!({"arcs_per_junction": arcs, "depth": depth});
    tried["seconds"]["contract"] = json!(contract_s);
    // Not "over": a record that can't be compared (NaN) refuses too.
    if !(arcs <= rules.tolerance && depth <= rules.tolerance) {
        let reason = format!(
            "the reused order made {:+.1}% arcs a junction and a {:+.1}% deeper tree than the fresh one (a fresh order over {:+.0}%)",
            arcs * 100.0,
            depth * 100.0,
            rules.tolerance * 100.0
        );
        return Err((reason, tried));
    }
    tried["reused"] = json!(true);
    tried["reason"] = json!(format!(
        "{} new junctions placed ({} joining cells), {} moved up, {} gone",
        placed.new, placed.joining, placed.moved, placed.dropped
    ));
    Ok(Ordered {
        hierarchy,
        order: placed.order,
        fresh: s.fresh.clone(),
        reuses: s.reuses + 1,
        reused: true,
        order_s: place_s,
        contract_s,
        report: tried,
    })
}
