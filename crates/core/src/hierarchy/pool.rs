//! A map's hierarchy and the profiles customized on it, loaded by the server
//! and CLI tools.
//!
//! The `.hier` beside a graph and every weights file beside it
//! (`<graph>.hier.<16 hex digits>`), each checked against the map: a file
//! of another map, hierarchy, format or weights version is refused with its
//! reason, and the map serves without it. A request's estimate is the
//! profile whose key is the request's own (λ = 1), or else the one that
//! bounds it with the least λ (`cost::lowering`); never one for a model
//! with a negative turn price.

use super::customize::{Estimate, Potentials};
use super::turn_table::{self, TurnTable};
use super::weights::{self, ArcWeights, Profile};
use super::{Down, Hierarchy, Loaded};
use crate::cost::{self, Params};
use crate::graph::Graph;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// One profile's weights, as loaded.
pub struct Pooled {
    /// The built-in's name, as the file gives it.
    pub name: String,
    /// What it was customized for: its lower-bound parameters, and whether
    /// each direction carries its least turn.
    pub params: Params,
    pub least_turn: bool,
    /// The key's hash under this binary (`Profile::key_hash`).
    pub key_hash: String,
    /// Complete normalized key stored in the weights metadata.
    pub key: serde_json::Value,
    pub path: PathBuf,
    pub potentials: Arc<Potentials>,
}

/// One profile's turn-table CCH, as loaded.
pub struct PooledTurnTable {
    pub name: String,
    pub params: Params,
    pub key_hash: String,
    pub key: serde_json::Value,
    pub path: PathBuf,
    pub table: Arc<TurnTable>,
}

/// A map's hierarchy and its profiles.
pub struct Pool {
    /// The hierarchy's id, as its file records it.
    pub id: String,
    pub path: PathBuf,
    /// The hierarchy topology shared by every profile, kept directly so
    /// [`topology`](Self::topology) never panics on an empty pool.
    pub topology: Arc<Hierarchy>,
    pub profiles: Vec<Pooled>,
    /// Turn-table CCH profiles loaded from `<hier>.<hash>.tt` sidecars.
    pub turn_tables: Vec<PooledTurnTable>,
    /// Shared inverse rank table (`order[rank] -> junction`), populated eagerly
    /// on load when turn-table sidecars are present.
    #[doc(hidden)]
    pub order: Arc<OnceLock<Vec<u32>>>,
    /// The downward lists, as mapped: what a customization on the server
    /// reads; queries never touch them.
    pub down: Arc<Down>,
    /// Weights files left out, each with its reason, for the log.
    pub refused: Vec<String>,
}

/// A weights file beside `hier`: its name is the hierarchy's and a dot and
/// 16 hex digits.
fn is_weights(hier: &Path, file: &Path) -> bool {
    let (Some(stem), Some(name)) = (hier.file_name().and_then(|n| n.to_str()), file.file_name().and_then(|n| n.to_str())) else {
        return false;
    };
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A turn-table CCH file beside `hier`: `<hier>.<16 hex digits>.tt`.
fn is_turn_table(hier: &Path, file: &Path) -> bool {
    let (Some(stem), Some(name)) = (hier.file_name().and_then(|n| n.to_str()), file.file_name().and_then(|n| n.to_str())) else {
        return false;
    };
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".tt"))
        .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl Pool {
    /// The hierarchy at `hier` (`hierarchy::path_for(graph)`) and every
    /// weights file beside it, made for `g`. Err: the hierarchy itself is
    /// refused (unreadable, another format, another map). A weights file
    /// refused is left out and named in `refused`.
    pub fn load(hier: &Path, g: &Graph) -> Result<Pool> {
        let Loaded { hierarchy, down, meta } = super::load(hier, g)?;
        let id = meta["id"].as_str().context("the hierarchy has no id")?.to_string();
        let arcs = hierarchy.n_arcs();
        let topology = Arc::new(hierarchy);
        let dir = match hier.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .with_context(|| format!("listing {}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        let mut files: Vec<PathBuf> = entries.iter().filter(|p| is_weights(hier, p)).cloned().collect();
        files.sort();
        let mut tt_files: Vec<PathBuf> = entries.into_iter().filter(|p| is_turn_table(hier, p)).collect();
        tt_files.sort();
        let down = Arc::new(down);
        let order = Arc::new(OnceLock::new());
        let mut pool = Pool {
            id,
            path: hier.to_path_buf(),
            topology: topology.clone(),
            profiles: Vec::new(),
            turn_tables: Vec::new(),
            order: order.clone(),
            down: down.clone(),
            refused: Vec::new(),
        };
        for path in files {
            match Self::profile(&path, g, &pool.id, arcs, &topology) {
                Ok(p) if pool.profiles.iter().any(|q| q.key == p.key) => {
                    pool.refused.push(format!("{}: the same profile as another file", path.display()));
                }
                Ok(p) => pool.profiles.push(p),
                Err(e) => pool.refused.push(format!("{}: {e:#}", path.display())),
            }
        }
        for path in tt_files {
            match Self::turn_table_profile(&path, g, &pool.id, &topology, &down, &order) {
                Ok(p) if pool.turn_tables.iter().any(|q| q.key == p.key) => {
                    pool.refused.push(format!("{}: the same turn-table profile as another file", path.display()));
                }
                Ok(p) => pool.turn_tables.push(p),
                Err(e) => pool.refused.push(format!("{}: {e:#}", path.display())),
            }
        }
        if pool.turn_tables.is_empty() {
            // Release any temporary inverse rank table built while validating a refused `.tt` file.
            pool.order = Arc::new(OnceLock::new());
        } else if let Err(e) = turn_table::io::ensure_order(&topology, &order) {
            // Corrupt rank permutation in `.hier`: refuse loaded `.tt` sidecars rather than panicking on query.
            for t in pool.turn_tables.drain(..) {
                pool.refused.push(format!("{}: invalid hierarchy rank permutation: {e:#}", t.path.display()));
            }
            pool.order = Arc::new(OnceLock::new());
        }
        Ok(pool)
    }

    fn turn_table_profile(
        path: &Path,
        g: &Graph,
        id: &str,
        topology: &Arc<Hierarchy>,
        down: &Arc<Down>,
        order: &Arc<OnceLock<Vec<u32>>>,
    ) -> Result<PooledTurnTable> {
        let loaded = turn_table::load(path, g, id, topology.clone(), down.clone(), order.clone())?;
        let key = &loaded.meta["key"];
        let params: Params = serde_json::from_value(key["params"].clone()).context("turn-table key has no parameters")?;
        let opened = key["opened"].as_bool().context("turn-table key has no opened flag")?;
        anyhow::ensure!(!opened, "turn-table sidecar must be customized with private streets closed");
        anyhow::ensure!(!params.sides, "turn-table sidecar cannot be built for sided walks");
        anyhow::ensure!(params.nonnegative_turns(), "turn-table sidecar has negative turn prices");
        anyhow::ensure!(
            !(params.is_car() && (!params.car_turn_per_km.is_finite() || params.car_turn_per_km > 0.0)),
            "turn-table sidecar cannot be built for leg-length-dependent car turn penalties"
        );
        let car_knobs: Option<crate::car::Knobs> = if params.is_car() {
            let k: crate::car::Knobs = serde_json::from_value(key["car_knobs"].clone()).context("car turn-table key missing car_knobs")?;
            anyhow::ensure!(k.nonnegative(), "car turn-table sidecar has negative or non-finite car_knobs");
            Some(k)
        } else {
            None
        };
        let name = loaded.meta["profile"].as_str().unwrap_or_default().to_string();
        let decoded = turn_table::Profile {
            name: name.clone(),
            params: params.clone(),
            car_knobs,
        };
        let key_hash = decoded.key_hash();
        let key = decoded.key();
        Ok(PooledTurnTable {
            name,
            params,
            key_hash,
            key,
            path: path.to_path_buf(),
            table: loaded.table,
        })
    }

    /// One weights file, checked: the map's, the hierarchy's, and on a map
    /// with private streets' facts customized with them open under today's
    /// rule (#92), so a leg that opens its own ends keeps an admissible
    /// estimate.
    fn profile(path: &Path, g: &Graph, id: &str, arcs: usize, topology: &Arc<Hierarchy>) -> Result<Pooled> {
        let w = weights::load(path, g, id, arcs)?;
        let key = &w.meta["key"];
        let params: Params = serde_json::from_value(key["params"].clone()).context("its key has no parameters")?;
        let least_turn = key["least_turn"].as_bool().context("its key has no least_turn")?;
        let opened = key["opened"].as_bool().context("its key has no opened")?;
        if !params.is_car() {
            anyhow::ensure!(opened, "customized with private streets closed; run `sidewinder hierarchy --customize` again");
            anyhow::ensure!(
                w.meta["rider_ends"]["rules"].as_u64() == Some(crate::rider_ends::RULES),
                "customized under another private-street rule; run `sidewinder hierarchy --customize` again"
            );
        }
        anyhow::ensure!(!least_turn || params.nonnegative_turns(), "least turns folded in under a negative turn price");
        let name = w.meta["profile"].as_str().unwrap_or_default().to_string();
        // The key as this binary writes it, from the decoded parameters, not
        // the file's text: JSON can change a float's last digit on the way
        // back, and a field added since the file was made has its default.
        let decoded = Profile {
            name: name.clone(),
            params: params.clone(),
            least_turn,
            opened,
        };
        let key_hash = decoded.key_hash();
        let key = decoded.key();
        let (ArcWeights::U16(_), ArcWeights::U16(_)) = (&w.up, &w.down) else {
            anyhow::bail!("not u16 weights");
        };
        Ok(Pooled {
            name,
            params,
            least_turn,
            key_hash,
            key,
            path: path.to_path_buf(),
            potentials: Arc::new(Potentials {
                topology: topology.clone(),
                up: w.up,
                down: w.down,
            }),
        })
    }

    /// The hierarchy shared by every profile (safe even on an empty pool).
    pub fn topology(&self) -> &Arc<Hierarchy> {
        &self.topology
    }

    /// A weights file anywhere (the server's cache of customized profiles),
    /// read and checked as one beside the hierarchy is.
    pub fn weights(&self, path: &Path, g: &Graph) -> Result<Pooled> {
        let topology = self.topology().clone();
        Self::profile(path, g, &self.id, topology.n_arcs(), &topology)
    }

    /// The estimate for a request's model `p` on `g`: the weights
    /// customized for `p`'s own lower-bound key, as they are; or else the
    /// profile that bounds `p` best, divided by what `p` can lower a cost
    /// to and with what it adds a metre (`cost::bound`, turn prices counted
    /// where least turns are folded in): the least divisor, then the least
    /// a metre, so more of the model's weight is the potential's (#17: a
    /// retry over Safer's highest rung takes the rung's). Between two
    /// profiles that differ from a built-in model only in their distance
    /// influence (Safer and a rung of its detour cap, #17), a blend of
    /// both (`blend`). None for a model with a negative turn price (the 1b
    /// review's second finding: the estimate would overestimate), a sided
    /// walk whose absent side costs less than its street, or a model no
    /// profile here bounds.
    pub fn potential_for(&self, g: &Graph, p: &Params) -> Option<Estimate> {
        Self::potential_among(g, p, &self.profiles.iter().collect::<Vec<_>>())
    }

    /// `potential_for` over these profiles: the pool's, and the server's
    /// cached ones beside them.
    pub fn potential_among(g: &Graph, p: &Params, profiles: &[&Pooled]) -> Option<Estimate> {
        if !p.nonnegative_turns()
            || (p.is_car() && !crate::car::knobs().nonnegative())
            || (p.sides && (p.absent_side_factor.is_nan() || p.absent_side_factor < 1.0))
        {
            return None;
        }
        let profile = Profile::of(g, "", p);
        let hash = profile.key_hash();
        let key = profile.key();
        if let Some(own) = profiles.iter().find(|x| x.key_hash == hash && x.key == key) {
            return Some(Estimate::exact(own.potentials.clone()));
        }
        if !p.custom
            && let Some(e) = Self::blend(&profile, profiles)
        {
            return Some(e);
        }
        profiles
            .iter()
            .filter_map(|x| cost::bound(&x.params, p, x.least_turn).map(|b| (x, b)))
            .min_by(|(_, a), (_, b)| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)))
            .map(|(x, (divide, per_m))| Estimate {
                potentials: x.potentials.clone(),
                divide,
                per_m,
                blend: None,
            })
    }

    /// The estimate for a model between two profiles that differ from it
    /// only in their distance influence, one lower and one higher (#17: a
    /// detour cap's retry, between Safer and Safer at a rung of the
    /// ladder, `plan::DETOUR_STEPS`). A stretch's weight is its time over
    /// its priority, plus its length times the distance influence, plus
    /// (folded in) the least turn out of its far end; all three models
    /// agree on everything but the influence, so the model's weight is
    /// exactly `1 - c` times the lower one's plus `c` times the higher
    /// one's, `c` its influence's share of the way from the lower's to the
    /// higher's, and the same sets of stretches are usable. Any way on then
    /// costs at least `1 - c` times the lower's potential plus `c` times
    /// the higher's (the least of a sum is at least the sum of the
    /// leasts). Each part is taken a little less, for the f32 sums, as
    /// `cost::bound` does. The nearest such pair; None without one.
    fn blend(profile: &Profile, profiles: &[&Pooled]) -> Option<Estimate> {
        let shape = |p: &Params, least_turn: bool| {
            let q = Params {
                distance_influence: 0.0,
                ..p.clone()
            };
            (serde_json::to_value(q).ok(), least_turn)
        };
        let own = shape(&profile.params, profile.least_turn);
        let d = profile.params.distance_influence;
        let influence = |x: &&&Pooled| x.params.distance_influence;
        let same: Vec<&&Pooled> = profiles.iter().filter(|x| shape(&x.params, x.least_turn) == own).collect();
        let lower = same.iter().filter(|x| influence(x) < d).max_by(|a, b| influence(a).total_cmp(&influence(b)))?;
        let upper = same.iter().filter(|x| influence(x) > d).min_by(|a, b| influence(a).total_cmp(&influence(b)))?;
        let (lo, hi) = (influence(lower), influence(upper));
        let c = (d - lo) / (hi - lo);
        let less = 1.0 - 1e-4;
        (c > 0.0 && c < 1.0).then(|| Estimate {
            potentials: lower.potentials.clone(),
            divide: 1.0 / ((1.0 - c) * less),
            per_m: 0.0,
            blend: Some((upper.potentials.clone(), c * less)),
        })
    }

    /// Exact matching turn-table CCH for `p` on `g`, when loaded.
    /// Never matches across different profiles, looser bounds, blends, or sided walks.
    pub fn turn_table_for(&self, g: &Graph, p: &Params) -> Option<Arc<TurnTable>> {
        if p.sides || self.turn_tables.is_empty() {
            return None;
        }
        let profile = turn_table::Profile::of(g, "", p)?;
        let hash = profile.key_hash();
        let key = profile.key();
        self.turn_tables.iter().find(|x| x.key_hash == hash && x.key == key).map(|x| x.table.clone())
    }

    /// Which profile `potential_for` takes for `p`, with its divisor and
    /// weight a metre: for logs, health and benches.
    pub fn which(&self, g: &Graph, p: &Params) -> Option<(&str, f32, f32)> {
        let e = self.potential_for(g, p)?;
        let x = self.profiles.iter().find(|x| Arc::ptr_eq(&x.potentials, &e.potentials))?;
        Some((x.name.as_str(), e.divide, e.per_m))
    }

    /// The private-street rule the pool's weights were customized under
    /// (#92, `rider_ends::Marks`): today's, for every rider's profile on a
    /// map with the facts (`profile` refuses any other); None when it has no
    /// rider's profile, so riders' estimates come from elsewhere.
    pub fn rider_ends(&self) -> Option<u64> {
        self.profiles.iter().any(|x| !x.params.is_car()).then_some(crate::rider_ends::RULES)
    }

    /// The profiles' names, in file order, without a built-in's rungs
    /// (`safer-at-1600`, #17), which serve only its detour cap's retries:
    /// what health lists.
    pub fn names(&self) -> Vec<&str> {
        self.profiles.iter().map(|x| x.name.as_str()).filter(|n| !n.contains("-at-")).collect()
    }

    /// Every profile's name, rungs too: what `serve` says it loaded, which
    /// `deploy/landmarks.py` checks against the region's pool.
    pub fn all_names(&self) -> Vec<&str> {
        self.profiles.iter().map(|x| x.name.as_str()).collect()
    }

    /// Turn-table CCH profiles loaded beside the hierarchy, in file order.
    pub fn turn_table_names(&self) -> Vec<&str> {
        self.turn_tables.iter().map(|x| x.name.as_str()).collect()
    }

    /// Heap bytes held by the shared inverse rank table (`order[rank] -> junction`),
    /// populated eagerly when turn-table sidecars are loaded.
    pub fn order_bytes(&self) -> usize {
        self.order.get().map_or(0, |o| o.capacity() * std::mem::size_of::<u32>())
    }

    /// Total mapped and heap bytes held by this pool: topology, downward lists,
    /// shared inverse rank table, profile weights, and turn-table sidecars.
    pub fn bytes(&self) -> usize {
        let h = &*self.topology;
        let d = &*self.down;
        let topo = 4 * (h.rank.len() + h.up_first.len() + h.up_head.len() + h.parent.len());
        let down = 4 * (d.first.len() + d.head.len() + d.arc.len());
        let weights: usize = self.profiles.iter().map(|p| p.potentials.up.bytes() + p.potentials.down.bytes()).sum();
        let tables: usize = self.turn_tables.iter().map(|t| t.table.bytes()).sum();
        topo + down + self.order_bytes() + weights + tables
    }
}
