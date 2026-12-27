//! Turn-Table Restricted PHAST (RPHAST) target selection and matrix query for
//! `M × N` and large `1 × N` queries on `SWTTCH01`.

use super::super::prefetch::{
    PrefetchScratch, prefetch_climb, prefetch_climb_v2, prefetch_climb_v3, prefetch_target_selection, prefetch_target_selection_v2,
    prefetch_target_selection_v3,
};
use super::super::query::{FwdParent, Outcome, ShortcutStep};
use super::super::unpack::{UnpackCache, UnpackCtx, UnpackCtxV2, UnpackCtxV3};
use super::super::v2::{ColdClimbBuf, V2Data};
use super::super::v3::format::{EvalMode, HotClimbFastV3, PORT_VALUE_MASK, RelaxSink, eval_entry_multi_outline, is_nonneg_finite};
use super::super::v3::{ColdClimbBufV3, V3Data, eval_entry_mode};
use super::super::{TurnTable, TurnTableRepr, V1Data, public_weight};
use super::{
    DirArcTables, MatrixCell, UnpackTarget, reconstruct_fwd_chain, same_edge_candidate, same_edge_cell, snap_eligible, unpack_and_verify, unpack_and_verify_v2,
    unpack_and_verify_v3,
};
use crate::cost::{INF, Metric};
use crate::graph::{Graph, NONE};
use crate::hierarchy::rank_map::{CompactRankMap, RankMap, ScratchRankMap};
use crate::search::{MAX_BYTES_KEPT, SearchControl, SearchStopped, Snap, WorkBatch, portion};
use std::collections::HashSet;

#[derive(Clone, Copy)]
struct TargetEnd {
    /// Dense node index in `TurnTableTargetSelection::ranks`.
    node: u32,
    /// Flat port index `port_off[node] + local_port` in `dist_out`.
    flat_port: u32,
    /// Local port index `0..deg(node)`.
    local_port: u16,
    /// Directed edge `tf` or `tb`.
    de: u32,
    /// Partial stretch cost onto the target snap.
    cost: f32,
}

#[derive(Clone, Copy)]
struct TargetSpec {
    snap: Snap,
    eligible: bool,
    fwd: Option<TargetEnd>,
    bwd: Option<TargetEnd>,
}

/// Precomputed downward subgraph `G_T` and pruned closed turn tables `T^*_x`
/// for a fixed set of `N` target snaps on a [`TurnTable`].
pub struct TurnTableTargetSelection {
    /// Sidecar format version this selection indexes (`1` = `SWTTCH01`, `2` = `SWTTCH02`, `3` = `SWTTCH03`).
    format_ver: u8,
    /// `distance_influence` evaluated during `SWTTCH03` target selection (`None` for V1/V2).
    param_d: Option<f32>,
    /// Selected CCH ranks descending (V1) or record positions ascending (V2/V3) (`0..K`).
    ranks: Vec<u32>,
    /// Maps selected rank -> dense node index `0..K` (`NONE` if absent).
    rank_pos: RankMap,
    /// Flat port offset per dense node (len `K + 1`).
    port_off: Vec<u32>,
    /// Incoming downward edge CSR offsets per dense node (len `K + 1`).
    first_edge: Vec<u32>,
    /// Flat source port index in `dist_out` (at higher node `from_node < i`).
    edge_src_port: Vec<u32>,
    /// Flat destination port index in `dist_in` (at node `i`).
    edge_dst_port: Vec<u32>,
    /// Downward shortcut weight `w` (`from_node -> i`).
    edge_weight: Vec<f32>,
    /// Winning segment index within the `(a, b)` envelope for `SWTTCH03` downward edges (empty for V1/V2).
    edge_seg_idx: Vec<u16>,
    /// Dense node index `from_node < i` (read only during shortcut unpacking).
    edge_from_node: Vec<u32>,
    /// Compact closed turn transition CSR offsets per dense node (len `K + 1`).
    first_turn: Vec<u32>,
    /// Flat incoming port index in `dist_in`.
    turn_in_port: Vec<u32>,
    /// Flat outgoing port index in `dist_out`.
    turn_out_port: Vec<u32>,
    /// Closed turn cost `T^*_x[p, q]`.
    turn_weight: Vec<f32>,
    /// Per-target finishing descriptors (len `N`).
    targets: Vec<TargetSpec>,
    /// Settled work units charged to `control` while constructing this selection.
    setup_work: usize,
}

impl TurnTableTargetSelection {
    /// Builds the restricted downward subgraph and pruned closed turn tables
    /// for target snaps `dsts`, honouring cancellation and work limits in `control`.
    pub fn new(tt: &TurnTable, g: &Graph, m: &Metric, dsts: &[Snap], control: &SearchControl) -> Result<Self, SearchStopped> {
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        match &tt.repr {
            TurnTableRepr::V1(v1) => Self::new_v1(tt, v1, g, m, dsts, control),
            TurnTableRepr::V2(v2) => Self::new_v2(tt, v2, g, m, dsts, control),
            TurnTableRepr::V3(v3) => Self::new_v3(tt, v3, g, m, dsts, control),
        }
    }

    fn empty_selection(format_ver: u8, param_d: Option<f32>, dsts: &[Snap]) -> Self {
        let targets = dsts
            .iter()
            .map(|&snap| TargetSpec {
                snap,
                eligible: false,
                fwd: None,
                bwd: None,
            })
            .collect();
        Self {
            format_ver,
            param_d,
            ranks: Vec::new(),
            rank_pos: RankMap::with_capacity(0),
            port_off: vec![0],
            first_edge: vec![0],
            edge_src_port: Vec::new(),
            edge_dst_port: Vec::new(),
            edge_weight: Vec::new(),
            edge_seg_idx: Vec::new(),
            edge_from_node: Vec::new(),
            first_turn: vec![0],
            turn_in_port: Vec::new(),
            turn_out_port: Vec::new(),
            turn_weight: Vec::new(),
            targets,
            setup_work: 0,
        }
    }

    fn new_v1(tt: &TurnTable, v1: &V1Data, g: &Graph, m: &Metric, dsts: &[Snap], control: &SearchControl) -> Result<Self, SearchStopped> {
        if tt.down.is_none() {
            return Ok(Self::empty_selection(1, None, dsts));
        }
        let h = &*tt.topology;
        let order = tt.order();
        if dsts.is_empty() {
            return Ok(Self::empty_selection(1, None, &[]));
        }

        let mut settled = 0usize;
        let mut work = control.batch();

        // Collect all finite target entry ranks and their elimination-tree ancestors.
        let mut seen = HashSet::with_capacity(dsts.len().saturating_mul(24).min(h.n_states()));
        let mut ranks = Vec::with_capacity(dsts.len().saturating_mul(24).min(h.n_states()));

        struct RawEnd {
            rank: u32,
            local_port: u16,
            de: u32,
            cost: f32,
        }
        let mut raw_targets: Vec<(Snap, bool, Option<RawEnd>, Option<RawEnd>)> = Vec::with_capacity(dsts.len());

        for &dst in dsts {
            if control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            let eligible = snap_eligible(g, m, &dst);
            if !eligible {
                raw_targets.push((dst, false, None, None));
                continue;
            }
            let et = dst.edge;
            let (tf, tb) = (et * 2, et * 2 + 1);
            let mut resolve_end = |de: u32, share: f64| -> Result<Option<RawEnd>, SearchStopped> {
                let w = public_weight(g, m, de);
                if !w.is_finite() {
                    return Ok(None);
                }
                let v = g.tail(de);
                let Some(port) = g.out_arcs(v).iter().position(|&a| a == de) else {
                    return Ok(None);
                };
                let r = h.rank[v as usize];
                let mut x = r;
                while x != NONE && seen.insert(x) {
                    if let Some(reason) = work.settle(settled) {
                        return Err(reason);
                    }
                    settled += 1;
                    ranks.push(x);
                    x = h.parent[x as usize];
                }
                Ok(Some(RawEnd {
                    rank: r,
                    local_port: port as u16,
                    de,
                    cost: portion(w, share),
                }))
            };
            let fwd = resolve_end(tf, dst.frac)?;
            let bwd = resolve_end(tb, 1.0 - dst.frac)?;
            raw_targets.push((dst, true, fwd, bwd));
        }
        drop(seen);

        if control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }

        ranks.sort_unstable_by(|a, b| b.cmp(a));
        let _ = prefetch_target_selection(tt, g, m, order, &ranks);
        let k = ranks.len();
        let mut rank_pos = RankMap::with_capacity(k);
        for (i, &r) in ranks.iter().enumerate() {
            rank_pos.insert(r, i as u32);
        }

        let mut port_off = Vec::with_capacity(k + 1);
        port_off.push(0u32);
        for &r in &ranks {
            let v = order[r as usize];
            let next = port_off.last().unwrap() + g.out_arcs(v).len() as u32;
            port_off.push(next);
        }
        let total_ports = *port_off.last().unwrap() as usize;
        let mut needed_out = vec![false; total_ports];

        let mut targets = Vec::with_capacity(raw_targets.len());
        for (snap, eligible, fwd, bwd) in raw_targets {
            let mut map_end = |raw: Option<RawEnd>| -> Option<TargetEnd> {
                let raw = raw?;
                let node = rank_pos.get(raw.rank);
                let flat_port = port_off[node as usize] + u32::from(raw.local_port);
                needed_out[flat_port as usize] = true;
                Some(TargetEnd {
                    node,
                    flat_port,
                    local_port: raw.local_port,
                    de: raw.de,
                    cost: raw.cost,
                })
            };
            let fwd = map_end(fwd);
            let bwd = map_end(bwd);
            targets.push(TargetSpec { snap, eligible, fwd, bwd });
        }

        // Pass 1: Pack all finite downward shortcut entries into `G_T` and mark
        // every higher-node outgoing port referenced by a downward edge.
        let mut first_edge = Vec::with_capacity(k + 1);
        first_edge.push(0u32);
        let mut edge_src_port = Vec::with_capacity(k.saturating_mul(8));
        let mut edge_dst_port = Vec::with_capacity(k.saturating_mul(8));
        let mut edge_weight = Vec::with_capacity(k.saturating_mul(8));
        let mut edge_from_node = Vec::with_capacity(k.saturating_mul(8));

        let dn_tables = DirArcTables::down(v1);
        for (i, &x) in ranks.iter().enumerate() {
            let dn_lo = v1.down_node_first[x as usize] as usize;
            let dn_hi = v1.down_node_first[x as usize + 1] as usize;
            if dn_lo < dn_hi {
                if let Some(reason) = work.settle(settled) {
                    return Err(reason);
                }
                settled += 1;
                let dst_base = port_off[i];
                dn_tables.scan_arcs(
                    h,
                    x,
                    dn_lo,
                    |y| {
                        let from_node = rank_pos.get(y);
                        debug_assert!(from_node != NONE && (from_node as usize) < i);
                        Some((from_node, port_off[from_node as usize]))
                    },
                    |&mut (from_node, src_base), _y, idx, a, b, w_arc| {
                        if (idx - dn_lo) & 63 == 63 {
                            if let Some(reason) = work.settle(settled) {
                                return Err(reason);
                            }
                            settled += 1;
                        }
                        let sp = src_base + a as u32;
                        needed_out[sp as usize] = true;
                        edge_src_port.push(sp);
                        edge_dst_port.push(dst_base + b as u32);
                        edge_weight.push(w_arc);
                        edge_from_node.push(from_node);
                        Ok(())
                    },
                )?;
            } else if i & 63 == 0 && control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            first_edge.push(edge_src_port.len() as u32);
        }

        // Pass 2: Precompute compact closed turn matrices `T^*_x` only for
        // outgoing ports actually needed by downward arcs or targets.
        let mut first_turn = Vec::with_capacity(k + 1);
        first_turn.push(0u32);
        let mut turn_in_port = Vec::with_capacity(k.saturating_mul(6));
        let mut turn_out_port = Vec::with_capacity(k.saturating_mul(6));
        let mut turn_weight = Vec::with_capacity(k.saturating_mul(6));
        let mut turns = Vec::new();
        let mut mat = Vec::new();

        for (i, &x) in ranks.iter().enumerate() {
            let p_lo = port_off[i] as usize;
            let p_hi = port_off[i + 1] as usize;
            let d = p_hi - p_lo;
            if needed_out[p_lo..p_hi].iter().any(|&need| need) {
                if let Some(reason) = work.settle(settled) {
                    return Err(reason);
                }
                settled += 1;
                let v = order[x as usize];
                let arcs = g.out_arcs(v);
                let loops = tt.loops_at(x);
                if loops.is_empty() {
                    for (p, &arc) in arcs.iter().enumerate() {
                        m.turns_from_allowed(arc ^ 1, &mut turns, |q, _| needed_out[p_lo + q]);
                        let in_p = (p_lo + p) as u32;
                        for (q, &t) in turns.iter().enumerate() {
                            if t.is_finite() {
                                turn_in_port.push(in_p);
                                turn_out_port.push((p_lo + q) as u32);
                                turn_weight.push(t);
                            }
                        }
                    }
                } else {
                    mat.clear();
                    mat.resize(d * d, INF);
                    for (p, &arc) in arcs.iter().enumerate() {
                        m.turns_from_allowed(arc ^ 1, &mut turns, |q, _| needed_out[p_lo + q]);
                        for (q, &t) in turns.iter().enumerate() {
                            if t.is_finite() {
                                mat[p * d + q] = t;
                            }
                        }
                    }
                    for &le in loops {
                        let q = le.q as usize;
                        if needed_out[p_lo + q] {
                            let idx = le.p as usize * d + q;
                            if le.w < mat[idx] {
                                mat[idx] = le.w;
                            }
                        }
                    }
                    for p in 0..d {
                        let in_p = (p_lo + p) as u32;
                        let row = &mat[p * d..(p + 1) * d];
                        for (q, &t) in row.iter().enumerate() {
                            if t.is_finite() {
                                turn_in_port.push(in_p);
                                turn_out_port.push((p_lo + q) as u32);
                                turn_weight.push(t);
                            }
                        }
                    }
                }
            } else if i & 63 == 0 && control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            first_turn.push(turn_in_port.len() as u32);
        }

        drop(work);
        Ok(Self {
            format_ver: 1,
            param_d: None,
            ranks,
            rank_pos,
            port_off,
            first_edge,
            edge_src_port,
            edge_dst_port,
            edge_weight,
            edge_seg_idx: Vec::new(),
            edge_from_node,
            first_turn,
            turn_in_port,
            turn_out_port,
            turn_weight,
            targets,
            setup_work: settled,
        })
    }

    fn new_v2(tt: &TurnTable, v2: &V2Data, g: &Graph, m: &Metric, dsts: &[Snap], control: &SearchControl) -> Result<Self, SearchStopped> {
        if dsts.is_empty() {
            return Ok(Self::empty_selection(2, None, &[]));
        }
        let h = &*tt.topology;
        let mut settled = 0usize;
        let mut work = control.batch();

        let mut seen = HashSet::with_capacity(dsts.len().saturating_mul(24).min(v2.n));
        let mut positions = Vec::with_capacity(dsts.len().saturating_mul(24).min(v2.n));

        struct RawEnd {
            pos: u32,
            local_port: u16,
            de: u32,
            cost: f32,
        }
        let mut raw_targets: Vec<(Snap, bool, Option<RawEnd>, Option<RawEnd>)> = Vec::with_capacity(dsts.len());

        let mut corrupt = false;
        for &dst in dsts {
            if control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            let eligible = snap_eligible(g, m, &dst);
            if !eligible {
                raw_targets.push((dst, false, None, None));
                continue;
            }
            let et = dst.edge;
            let (tf, tb) = (et * 2, et * 2 + 1);
            let mut resolve_end = |de: u32, share: f64, is_corrupt: &mut bool| -> Result<Option<RawEnd>, SearchStopped> {
                let w = public_weight(g, m, de);
                if !w.is_finite() {
                    return Ok(None);
                }
                let v = g.tail(de);
                let Some(port) = g.out_arcs(v).iter().position(|&a| a == de) else {
                    return Ok(None);
                };
                let start_pos = v2.rank_to_pos(h.rank[v as usize]);
                let mut x = start_pos;
                while x != NONE && seen.insert(x) {
                    if let Some(reason) = work.settle(settled) {
                        return Err(reason);
                    }
                    settled += 1;
                    positions.push(x);
                    let Some(par) = v2.record_parent_pos(x) else {
                        *is_corrupt = true;
                        return Ok(None);
                    };
                    x = par;
                }
                Ok(Some(RawEnd {
                    pos: start_pos,
                    local_port: port as u16,
                    de,
                    cost: portion(w, share),
                }))
            };
            let fwd = resolve_end(tf, dst.frac, &mut corrupt)?;
            if corrupt {
                return Ok(Self::empty_selection(2, None, dsts));
            }
            let bwd = resolve_end(tb, 1.0 - dst.frac, &mut corrupt)?;
            if corrupt {
                return Ok(Self::empty_selection(2, None, dsts));
            }
            raw_targets.push((dst, true, fwd, bwd));
        }
        drop(seen);

        if control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }

        // Ascending `pos` puts every ancestor strictly before its descendants (`y_pos < x_pos`).
        positions.sort_unstable();
        let _ = prefetch_target_selection_v2(v2, g, m, &positions);
        let k = positions.len();
        let mut rank_pos = RankMap::with_capacity(k);
        for (i, &p) in positions.iter().enumerate() {
            rank_pos.insert(p, i as u32);
        }

        let mut port_off = Vec::with_capacity(k + 1);
        port_off.push(0u32);
        for &p in &positions {
            let Some(deg) = v2.record_deg(p) else {
                return Ok(Self::empty_selection(2, None, dsts));
            };
            port_off.push(port_off.last().unwrap() + deg as u32);
        }
        let total_ports = *port_off.last().unwrap() as usize;
        let mut needed_out = vec![false; total_ports];

        let mut targets = Vec::with_capacity(raw_targets.len());
        for (snap, eligible, fwd, bwd) in raw_targets {
            let mut map_end = |raw: Option<RawEnd>| -> Option<TargetEnd> {
                let raw = raw?;
                let node = rank_pos.get(raw.pos);
                let node_deg = (port_off[node as usize + 1] - port_off[node as usize]) as usize;
                if usize::from(raw.local_port) >= node_deg {
                    corrupt = true;
                    return None;
                }
                let flat_port = port_off[node as usize] + u32::from(raw.local_port);
                needed_out[flat_port as usize] = true;
                Some(TargetEnd {
                    node,
                    flat_port,
                    local_port: raw.local_port,
                    de: raw.de,
                    cost: raw.cost,
                })
            };
            let fwd = map_end(fwd);
            let bwd = map_end(bwd);
            if corrupt {
                return Ok(Self::empty_selection(2, None, dsts));
            }
            targets.push(TargetSpec { snap, eligible, fwd, bwd });
        }

        // Pass 1: Pack finite downward shortcuts (`y_pos -> x_pos`) into `G_T`
        // and mark every ancestor outgoing port referenced by a downward edge.
        let mut first_edge = Vec::with_capacity(k + 1);
        first_edge.push(0u32);
        let mut edge_src_port = Vec::with_capacity(k.saturating_mul(8));
        let mut edge_dst_port = Vec::with_capacity(k.saturating_mul(8));
        let mut edge_weight = Vec::with_capacity(k.saturating_mul(8));
        let mut edge_from_node = Vec::with_capacity(k.saturating_mul(8));
        let mut cold_buf = ColdClimbBuf::default();

        enum ScanErr {
            Stopped(SearchStopped),
            Corrupt,
        }

        for (i, &x_pos) in positions.iter().enumerate() {
            let dst_base = port_off[i];
            let dst_deg = (port_off[i + 1] - dst_base) as usize;
            if v2.is_hot(x_pos) {
                let Some(rec) = v2.hot_climb(x_pos) else {
                    return Ok(Self::empty_selection(2, None, dsts));
                };
                if rec.deg != dst_deg {
                    return Ok(Self::empty_selection(2, None, dsts));
                }
                if rec.tot_dn > 0 {
                    if let Some(reason) = work.settle(settled) {
                        return Err(reason);
                    }
                    settled += 1;
                    let mut missing_ancestor = false;
                    let res = rec.scan_arcs::<false, (u32, u32, usize), ScanErr>(
                        |y_pos| {
                            let from_node = rank_pos.get(y_pos);
                            if from_node == NONE || (from_node as usize) >= i {
                                missing_ancestor = true;
                                return None;
                            }
                            let src_base = port_off[from_node as usize];
                            let src_deg = (port_off[from_node as usize + 1] - src_base) as usize;
                            Some((from_node, src_base, src_deg))
                        },
                        |&mut (from_node, src_base, src_deg), idx, a, b, w_arc| {
                            if a >= src_deg || b >= dst_deg {
                                return Err(ScanErr::Corrupt);
                            }
                            if idx & 63 == 63 {
                                if let Some(reason) = work.settle(settled) {
                                    return Err(ScanErr::Stopped(reason));
                                }
                                settled += 1;
                            }
                            let sp = src_base + a as u32;
                            needed_out[sp as usize] = true;
                            edge_src_port.push(sp);
                            edge_dst_port.push(dst_base + b as u32);
                            edge_weight.push(w_arc);
                            edge_from_node.push(from_node);
                            Ok(())
                        },
                    );
                    match res {
                        Ok(()) if !missing_ancestor => {}
                        Ok(()) | Err(ScanErr::Corrupt) => return Ok(Self::empty_selection(2, None, dsts)),
                        Err(ScanErr::Stopped(reason)) => return Err(reason),
                    }
                } else if i & 63 == 0 && control.is_cancelled() {
                    return Err(SearchStopped::Cancelled);
                }
            } else {
                let Some(cold_rec) = v2.cold_climb(x_pos, &mut cold_buf) else {
                    return Ok(Self::empty_selection(2, None, dsts));
                };
                if cold_rec.deg != dst_deg {
                    return Ok(Self::empty_selection(2, None, dsts));
                }
                if cold_rec.tot_dn > 0 {
                    if let Some(reason) = work.settle(settled) {
                        return Err(reason);
                    }
                    settled += 1;
                    let mut missing_ancestor = false;
                    let res = cold_rec.scan_arcs::<false, (u32, u32, usize), ScanErr>(
                        |y_pos| {
                            let from_node = rank_pos.get(y_pos);
                            if from_node == NONE || (from_node as usize) >= i {
                                missing_ancestor = true;
                                return None;
                            }
                            let src_base = port_off[from_node as usize];
                            let src_deg = (port_off[from_node as usize + 1] - src_base) as usize;
                            Some((from_node, src_base, src_deg))
                        },
                        |&mut (from_node, src_base, src_deg), idx, a, b, w_arc| {
                            if a >= src_deg || b >= dst_deg {
                                return Err(ScanErr::Corrupt);
                            }
                            if idx & 63 == 63 {
                                if let Some(reason) = work.settle(settled) {
                                    return Err(ScanErr::Stopped(reason));
                                }
                                settled += 1;
                            }
                            let sp = src_base + a as u32;
                            needed_out[sp as usize] = true;
                            edge_src_port.push(sp);
                            edge_dst_port.push(dst_base + b as u32);
                            edge_weight.push(w_arc);
                            edge_from_node.push(from_node);
                            Ok(())
                        },
                    );
                    match res {
                        Ok(()) if !missing_ancestor => {}
                        Ok(()) | Err(ScanErr::Corrupt) => return Ok(Self::empty_selection(2, None, dsts)),
                        Err(ScanErr::Stopped(reason)) => return Err(reason),
                    }
                } else if i & 63 == 0 && control.is_cancelled() {
                    return Err(SearchStopped::Cancelled);
                }
            }
            first_edge.push(edge_src_port.len() as u32);
        }

        // Pass 2: Precompute compact closed turn matrices `T^*_x` only for
        // needed outgoing ports — hot nodes read embedded `t_star` with ZERO `.swmap` reads!
        let mut first_turn = Vec::with_capacity(k + 1);
        first_turn.push(0u32);
        let mut turn_in_port = Vec::with_capacity(k.saturating_mul(6));
        let mut turn_out_port = Vec::with_capacity(k.saturating_mul(6));
        let mut turn_weight = Vec::with_capacity(k.saturating_mul(6));
        let mut turns = Vec::new();
        let mut mat = Vec::new();

        for (i, &x_pos) in positions.iter().enumerate() {
            let p_lo = port_off[i] as usize;
            let p_hi = port_off[i + 1] as usize;
            let d = p_hi - p_lo;
            if needed_out[p_lo..p_hi].iter().any(|&need| need) {
                if let Some(reason) = work.settle(settled) {
                    return Err(reason);
                }
                settled += 1;
                if v2.is_hot(x_pos) {
                    let Some(rec) = v2.hot_climb(x_pos) else {
                        return Ok(Self::empty_selection(2, None, dsts));
                    };
                    let t_star = rec.t_star;
                    for p in 0..d {
                        let in_p = (p_lo + p) as u32;
                        let row = &t_star[p * d..(p + 1) * d];
                        for (q, &t) in row.iter().enumerate() {
                            if needed_out[p_lo + q] && t.is_finite() {
                                turn_in_port.push(in_p);
                                turn_out_port.push((p_lo + q) as u32);
                                turn_weight.push(t);
                            }
                        }
                    }
                } else {
                    let Some(cold_rec) = v2.cold_climb(x_pos, &mut cold_buf) else {
                        return Ok(Self::empty_selection(2, None, dsts));
                    };
                    if (cold_rec.node_id as usize) >= g.n_nodes() {
                        return Ok(Self::empty_selection(2, None, dsts));
                    }
                    let arcs = g.out_arcs(cold_rec.node_id);
                    if arcs.len() != d || cold_rec.deg != d {
                        return Ok(Self::empty_selection(2, None, dsts));
                    }
                    if cold_rec.loops.is_empty() {
                        for (p, &arc) in arcs.iter().enumerate() {
                            m.turns_from_allowed(arc ^ 1, &mut turns, |q, _| needed_out[p_lo + q]);
                            let in_p = (p_lo + p) as u32;
                            for (q, &t) in turns.iter().enumerate() {
                                if t.is_finite() {
                                    turn_in_port.push(in_p);
                                    turn_out_port.push((p_lo + q) as u32);
                                    turn_weight.push(t);
                                }
                            }
                        }
                    } else {
                        mat.clear();
                        mat.resize(d * d, INF);
                        for (p, &arc) in arcs.iter().enumerate() {
                            m.turns_from_allowed(arc ^ 1, &mut turns, |q, _| needed_out[p_lo + q]);
                            for (q, &t) in turns.iter().enumerate() {
                                if t.is_finite() {
                                    mat[p * d + q] = t;
                                }
                            }
                        }
                        for &le in cold_rec.loops {
                            let q = le.q as usize;
                            if needed_out[p_lo + q] {
                                let idx = le.p as usize * d + q;
                                if le.w < mat[idx] {
                                    mat[idx] = le.w;
                                }
                            }
                        }
                        for p in 0..d {
                            let in_p = (p_lo + p) as u32;
                            let row = &mat[p * d..(p + 1) * d];
                            for (q, &t) in row.iter().enumerate() {
                                if t.is_finite() {
                                    turn_in_port.push(in_p);
                                    turn_out_port.push((p_lo + q) as u32);
                                    turn_weight.push(t);
                                }
                            }
                        }
                    }
                }
            } else if i & 63 == 0 && control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            first_turn.push(turn_in_port.len() as u32);
        }

        drop(work);
        Ok(Self {
            format_ver: 2,
            param_d: None,
            ranks: positions,
            rank_pos,
            port_off,
            first_edge,
            edge_src_port,
            edge_dst_port,
            edge_weight,
            edge_seg_idx: Vec::new(),
            edge_from_node,
            first_turn,
            turn_in_port,
            turn_out_port,
            turn_weight,
            targets,
            setup_work: settled,
        })
    }

    fn new_v3(tt: &TurnTable, v3: &V3Data, g: &Graph, m: &Metric, dsts: &[Snap], control: &SearchControl) -> Result<Self, SearchStopped> {
        let d = m.p.distance_influence;
        if dsts.is_empty() || m.is_car() || !v3.spec().contains(d) {
            return Ok(Self::empty_selection(3, Some(d), dsts));
        }
        let eval_mode = v3.eval_mode(d);
        let h = &*tt.topology;
        let mut settled = 0usize;
        let mut work = control.batch();

        let mut seen = CompactRankMap::default();
        let mut positions = Vec::with_capacity(dsts.len().saturating_mul(24).min(v3.n));

        struct RawEnd {
            pos: u32,
            local_port: u16,
            de: u32,
            cost: f32,
        }
        let mut raw_targets: Vec<(Snap, bool, Option<RawEnd>, Option<RawEnd>)> = Vec::with_capacity(dsts.len());

        let mut corrupt = false;
        for &dst in dsts {
            if control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            let eligible = snap_eligible(g, m, &dst);
            if !eligible {
                raw_targets.push((dst, false, None, None));
                continue;
            }
            let et = dst.edge;
            let (tf, tb) = (et * 2, et * 2 + 1);
            let mut resolve_end = |de: u32, share: f64, is_corrupt: &mut bool| -> Result<Option<RawEnd>, SearchStopped> {
                let w = public_weight(g, m, de);
                if !w.is_finite() {
                    return Ok(None);
                }
                let v = g.tail(de);
                let Some(port) = g.out_arcs(v).iter().position(|&a| a == de) else {
                    return Ok(None);
                };
                let Some(start_pos) = h.rank.get(v as usize).copied().and_then(|r| v3.rank_to_pos_checked(r)) else {
                    *is_corrupt = true;
                    return Ok(None);
                };
                let mut x = start_pos;
                while x != NONE && seen.get(x) == NONE {
                    seen.insert(x, 1);
                    if let Some(reason) = work.settle(settled) {
                        return Err(reason);
                    }
                    settled += 1;
                    positions.push(x);
                    let Some(par) = v3.record_parent_pos(x) else {
                        *is_corrupt = true;
                        return Ok(None);
                    };
                    x = par;
                }
                Ok(Some(RawEnd {
                    pos: start_pos,
                    local_port: port as u16,
                    de,
                    cost: portion(w, share),
                }))
            };
            let fwd = resolve_end(tf, dst.frac, &mut corrupt)?;
            if corrupt {
                return Ok(Self::empty_selection(3, Some(d), dsts));
            }
            let bwd = resolve_end(tb, 1.0 - dst.frac, &mut corrupt)?;
            if corrupt {
                return Ok(Self::empty_selection(3, Some(d), dsts));
            }
            raw_targets.push((dst, true, fwd, bwd));
        }
        drop(seen);

        if control.is_cancelled() {
            return Err(SearchStopped::Cancelled);
        }

        // Ascending `pos` puts every ancestor strictly before its descendants (`y_pos < x_pos`).
        positions.sort_unstable();
        let _ = prefetch_target_selection_v3(v3, g, m, &positions);
        let k = positions.len();
        let mut rank_pos = RankMap::with_capacity(k);
        for (i, &p) in positions.iter().enumerate() {
            rank_pos.insert(p, i as u32);
        }

        let mut port_off = Vec::with_capacity(k + 1);
        port_off.push(0u32);
        for &p in &positions {
            let Some(deg) = v3.record_deg(p) else {
                return Ok(Self::empty_selection(3, Some(d), dsts));
            };
            port_off.push(port_off.last().unwrap() + deg as u32);
        }
        let total_ports = *port_off.last().unwrap() as usize;
        let mut needed_out = vec![false; total_ports];

        let mut targets = Vec::with_capacity(raw_targets.len());
        for (snap, eligible, fwd, bwd) in raw_targets {
            let mut map_end = |raw: Option<RawEnd>| -> Option<TargetEnd> {
                let raw = raw?;
                let node = rank_pos.get(raw.pos);
                let node_deg = (port_off[node as usize + 1] - port_off[node as usize]) as usize;
                if usize::from(raw.local_port) >= node_deg {
                    corrupt = true;
                    return None;
                }
                let flat_port = port_off[node as usize] + u32::from(raw.local_port);
                needed_out[flat_port as usize] = true;
                Some(TargetEnd {
                    node,
                    flat_port,
                    local_port: raw.local_port,
                    de: raw.de,
                    cost: raw.cost,
                })
            };
            let fwd = map_end(fwd);
            let bwd = map_end(bwd);
            if corrupt {
                return Ok(Self::empty_selection(3, Some(d), dsts));
            }
            targets.push(TargetSpec { snap, eligible, fwd, bwd });
        }

        // Pass 1: Evaluate parametric downward shortcuts (`y_pos -> x_pos`) at `d` into `G_T`
        // and mark every ancestor outgoing port referenced by a downward edge.
        let mut first_edge = Vec::with_capacity(k + 1);
        first_edge.push(0u32);
        let mut edges_out = PackDownEdgesV3::with_capacity(k.saturating_mul(8));
        let mut cold_buf = ColdClimbBufV3::default();

        for (i, &x_pos) in positions.iter().enumerate() {
            let dst_base = port_off[i];
            let dst_deg = (port_off[i + 1] - dst_base) as usize;
            if v3.is_hot(x_pos) {
                let Some(rec) = v3.hot_climb_fast(x_pos) else {
                    return Ok(Self::empty_selection(3, Some(d), dsts));
                };
                if rec.deg != dst_deg {
                    return Ok(Self::empty_selection(3, Some(d), dsts));
                }
                if rec.tot_dn_entries > 0 {
                    if let Some(reason) = work.settle(settled) {
                        return Err(reason);
                    }
                    settled += 1;
                    match pack_hot_down_v3(
                        &rec,
                        x_pos,
                        i,
                        dst_base,
                        dst_deg,
                        d,
                        eval_mode,
                        &rank_pos,
                        &port_off,
                        &mut needed_out,
                        &mut edges_out,
                        &mut work,
                        &mut settled,
                    ) {
                        Ok(()) => {}
                        Err(PackScanErr::Corrupt) => return Ok(Self::empty_selection(3, Some(d), dsts)),
                        Err(PackScanErr::Stopped(reason)) => return Err(reason),
                    }
                } else if i & 63 == 0 && control.is_cancelled() {
                    return Err(SearchStopped::Cancelled);
                }
            } else {
                let Some(cold_rec) = v3.cold_climb(x_pos, &mut cold_buf) else {
                    return Ok(Self::empty_selection(3, Some(d), dsts));
                };
                if cold_rec.deg != dst_deg {
                    return Ok(Self::empty_selection(3, Some(d), dsts));
                }
                if cold_rec.tot_dn_entries > 0 {
                    if let Some(reason) = work.settle(settled) {
                        return Err(reason);
                    }
                    settled += 1;
                    let mut missing_ancestor = false;
                    let mut e_seen = 0usize;
                    let res = cold_rec.scan_arcs_filtered::<false, false, (u32, u32, usize), PackScanErr>(
                        d,
                        eval_mode,
                        u64::MAX,
                        || PackScanErr::Corrupt,
                        |y_pos| {
                            let from_node = rank_pos.get(y_pos);
                            if from_node == NONE || (from_node as usize) >= i {
                                missing_ancestor = true;
                                return None;
                            }
                            let src_base = port_off[from_node as usize];
                            let src_deg = (port_off[from_node as usize + 1] - src_base) as usize;
                            Some((from_node, src_base, src_deg))
                        },
                        |&mut (from_node, src_base, src_deg), a, b, w_arc, seg_rel, _seg_flat| {
                            if a >= src_deg || b >= dst_deg {
                                return Err(PackScanErr::Corrupt);
                            }
                            if e_seen & 63 == 63 {
                                if let Some(reason) = work.settle(settled) {
                                    return Err(PackScanErr::Stopped(reason));
                                }
                                settled += 1;
                            }
                            e_seen += 1;
                            let sp = src_base + a as u32;
                            needed_out[sp as usize] = true;
                            edges_out.src_port.push(sp);
                            edges_out.dst_port.push(dst_base + b as u32);
                            edges_out.weight.push(w_arc);
                            edges_out.seg_idx.push(seg_rel as u16);
                            edges_out.from_node.push(from_node);
                            Ok(())
                        },
                    );
                    match res {
                        Ok(()) if !missing_ancestor => {}
                        Ok(()) | Err(PackScanErr::Corrupt) => return Ok(Self::empty_selection(3, Some(d), dsts)),
                        Err(PackScanErr::Stopped(reason)) => return Err(reason),
                    }
                } else if i & 63 == 0 && control.is_cancelled() {
                    return Err(SearchStopped::Cancelled);
                }
            }
            first_edge.push(edges_out.src_port.len() as u32);
        }
        let PackDownEdgesV3 {
            src_port: edge_src_port,
            dst_port: edge_dst_port,
            weight: edge_weight,
            seg_idx: edge_seg_idx,
            from_node: edge_from_node,
        } = edges_out;

        // Pass 2: Precompute compact closed turn matrices `T^*_x(d)` only for
        // needed outgoing ports — hot nodes read embedded `t_raw` (+ loops at `d`) with ZERO `.swmap` reads!
        let mut first_turn = Vec::with_capacity(k + 1);
        first_turn.push(0u32);
        let mut turn_in_port = Vec::with_capacity(k.saturating_mul(6));
        let mut turn_out_port = Vec::with_capacity(k.saturating_mul(6));
        let mut turn_weight = Vec::with_capacity(k.saturating_mul(6));
        let mut turns = Vec::new();
        let mut mat = Vec::new();
        let mut hot_t_star = Vec::new();

        for (i, &x_pos) in positions.iter().enumerate() {
            let p_lo = port_off[i] as usize;
            let p_hi = port_off[i + 1] as usize;
            let deg = p_hi - p_lo;
            if needed_out[p_lo..p_hi].iter().any(|&need| need) {
                if let Some(reason) = work.settle(settled) {
                    return Err(reason);
                }
                settled += 1;
                if v3.is_hot(x_pos) {
                    let Some(t_star) = v3.hot_turns_at(x_pos, deg, d, eval_mode, &mut hot_t_star) else {
                        return Ok(Self::empty_selection(3, Some(d), dsts));
                    };
                    for p in 0..deg {
                        let in_p = (p_lo + p) as u32;
                        let row = &t_star[p * deg..(p + 1) * deg];
                        for (q, &t) in row.iter().enumerate() {
                            if t.is_nan() || t < 0.0 {
                                return Ok(Self::empty_selection(3, Some(d), dsts));
                            }
                            if needed_out[p_lo + q] && t < INF {
                                turn_in_port.push(in_p);
                                turn_out_port.push((p_lo + q) as u32);
                                turn_weight.push(t);
                            }
                        }
                    }
                } else {
                    let Some(cold_rec) = v3.cold_climb(x_pos, &mut cold_buf) else {
                        return Ok(Self::empty_selection(3, Some(d), dsts));
                    };
                    if (cold_rec.node_id as usize) >= g.n_nodes() {
                        return Ok(Self::empty_selection(3, Some(d), dsts));
                    }
                    let arcs = g.out_arcs(cold_rec.node_id);
                    if arcs.len() != deg || cold_rec.deg != deg {
                        return Ok(Self::empty_selection(3, Some(d), dsts));
                    }
                    if cold_rec.loops.is_empty() {
                        for (p, &arc) in arcs.iter().enumerate() {
                            m.turns_from_allowed(arc ^ 1, &mut turns, |q, _| needed_out[p_lo + q]);
                            let in_p = (p_lo + p) as u32;
                            for (q, &t) in turns.iter().enumerate() {
                                if t.is_finite() {
                                    turn_in_port.push(in_p);
                                    turn_out_port.push((p_lo + q) as u32);
                                    turn_weight.push(t);
                                }
                            }
                        }
                    } else {
                        mat.clear();
                        mat.resize(deg * deg, INF);
                        for (p, &arc) in arcs.iter().enumerate() {
                            m.turns_from_allowed(arc ^ 1, &mut turns, |q, _| needed_out[p_lo + q]);
                            for (q, &t) in turns.iter().enumerate() {
                                if t.is_finite() {
                                    mat[p * deg + q] = t;
                                }
                            }
                        }
                        for l in cold_rec.loops {
                            let q = l.q as usize;
                            if needed_out[p_lo + q] {
                                let s0 = l.seg_start as usize;
                                let s1 = s0 + usize::from(l.seg_len);
                                let (lw, _) = eval_entry_mode(&cold_rec.loop_segs[s0..s1], d, eval_mode);
                                if !lw.is_finite() || lw < 0.0 {
                                    return Ok(Self::empty_selection(3, Some(d), dsts));
                                }
                                let idx = l.p as usize * deg + q;
                                if lw < mat[idx] {
                                    mat[idx] = lw;
                                }
                            }
                        }
                        for p in 0..deg {
                            let in_p = (p_lo + p) as u32;
                            let row = &mat[p * deg..(p + 1) * deg];
                            for (q, &t) in row.iter().enumerate() {
                                if t.is_finite() {
                                    turn_in_port.push(in_p);
                                    turn_out_port.push((p_lo + q) as u32);
                                    turn_weight.push(t);
                                }
                            }
                        }
                    }
                }
            } else if i & 63 == 0 && control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            first_turn.push(turn_in_port.len() as u32);
        }

        drop(work);
        Ok(Self {
            format_ver: 3,
            param_d: Some(d),
            ranks: positions,
            rank_pos,
            port_off,
            first_edge,
            edge_src_port,
            edge_dst_port,
            edge_weight,
            edge_seg_idx,
            edge_from_node,
            first_turn,
            turn_in_port,
            turn_out_port,
            turn_weight,
            targets,
            setup_work: settled,
        })
    }

    /// Unbounded convenience wrapper around [`Self::new`] for offline tools and tests.
    pub fn new_uncontrolled(tt: &TurnTable, g: &Graph, m: &Metric, dsts: &[Snap]) -> Self {
        Self::new(tt, g, m, dsts, &SearchControl::unlimited()).expect("uncontrolled target selection never stops")
    }

    /// Work units charged while building this selection.
    pub fn setup_work(&self) -> usize {
        self.setup_work
    }

    pub fn n_targets(&self) -> usize {
        self.targets.len()
    }

    pub fn n_selected_nodes(&self) -> usize {
        self.ranks.len()
    }

    pub fn n_selected_edges(&self) -> usize {
        self.edge_src_port.len()
    }

    pub fn n_selected_turns(&self) -> usize {
        self.turn_in_port.len()
    }

    pub fn bytes(&self) -> usize {
        self.ranks.capacity() * 4
            + self.rank_pos.bytes()
            + self.port_off.capacity() * 4
            + self.first_edge.capacity() * 4
            + (self.edge_src_port.capacity() + self.edge_dst_port.capacity() + self.edge_weight.capacity() + self.edge_from_node.capacity()) * 4
            + self.edge_seg_idx.capacity() * 2
            + self.first_turn.capacity() * 4
            + (self.turn_in_port.capacity() + self.turn_out_port.capacity() + self.turn_weight.capacity()) * 4
            + self.targets.capacity() * std::mem::size_of::<TargetSpec>()
    }
}

#[inline]
fn selection_matches(sel: &TurnTableTargetSelection, tt: &TurnTable, m: &Metric) -> bool {
    if sel.format_ver != tt.format_version() {
        return false;
    }
    if let TurnTableRepr::V3(v3) = &tt.repr {
        let d = m.p.distance_influence;
        !m.is_car() && v3.spec().contains(d) && sel.param_d.is_some_and(|sd| sd.to_bits() == d.to_bits())
    } else {
        true
    }
}

#[derive(Clone, Copy)]
struct RphastFwdNode {
    rank: u32,
    dist_off: u32,
    deg: u16,
}

#[derive(Clone, Copy)]
struct RphastCtx<'a, 'g> {
    tt: &'a TurnTable,
    v1: &'a V1Data,
    g: &'g Graph,
    m: &'a Metric<'g>,
    order: &'a [u32],
}

#[derive(Clone, Copy)]
struct RphastCtxV2<'a, 'g> {
    tt: &'a TurnTable,
    v2: &'a V2Data,
    g: &'g Graph,
    m: &'a Metric<'g>,
}

#[derive(Clone, Copy)]
struct RphastCtxV3<'a, 'g> {
    tt: &'a TurnTable,
    v3: &'a V3Data,
    g: &'g Graph,
    m: &'a Metric<'g>,
    d: f32,
}

/// Reusable scratch space for Turn-Table RPHAST one-to-many and many-to-many queries.
#[derive(Default)]
pub struct TurnTableRphastQuery {
    slot_f: ScratchRankMap,
    nodes_f: Vec<RphastFwdNode>,
    dist_f: Vec<f32>,
    parent_f: Vec<FwdParent>,
    out_f_tmp: Vec<f32>,
    best_in_tmp: Vec<u16>,
    turns: Vec<f32>,
    dist_in: Vec<f32>,
    dist_out: Vec<f32>,
    down_parent_edge: Vec<u32>,
    best_in_port: Vec<u32>,
    node_seeded: Vec<bool>,
    fwd_chain: Vec<ShortcutStep>,
    bwd_chain: Vec<ShortcutStep>,
    cold_climb: ColdClimbBuf,
    cold_climb_v3: ColdClimbBufV3,
    hot_t_star: Vec<f32>,
    unpack_cache: UnpackCache,
    des: Vec<u32>,
    prefetch: PrefetchScratch,
}

impl TurnTableRphastQuery {
    pub fn bytes(&self) -> usize {
        self.slot_f.bytes()
            + self.nodes_f.capacity() * std::mem::size_of::<RphastFwdNode>()
            + (self.dist_f.capacity()
                + self.out_f_tmp.capacity()
                + self.turns.capacity()
                + self.dist_in.capacity()
                + self.dist_out.capacity()
                + self.down_parent_edge.capacity()
                + self.best_in_port.capacity()
                + self.hot_t_star.capacity()
                + self.des.capacity())
                * 4
            + self.best_in_tmp.capacity() * 2
            + self.parent_f.capacity() * std::mem::size_of::<FwdParent>()
            + self.node_seeded.capacity()
            + (self.fwd_chain.capacity() + self.bwd_chain.capacity()) * std::mem::size_of::<ShortcutStep>()
            + self.cold_climb.bytes()
            + self.cold_climb_v3.bytes()
            + self.unpack_cache.bytes()
            + self.prefetch.bytes()
    }

    pub fn trim(&mut self) {
        self.unpack_cache.reset();
        if self.bytes() > MAX_BYTES_KEPT {
            *self = Self::default();
        }
    }

    fn reset_forward(&mut self) {
        if self.slot_f.bytes() > MAX_BYTES_KEPT {
            self.slot_f = ScratchRankMap::default();
        } else {
            self.slot_f.clear();
        }
        self.nodes_f.clear();
        self.dist_f.clear();
        self.parent_f.clear();
    }

    #[inline]
    fn ensure_fwd_node<const TRACK_PARENTS: bool>(&mut self, r: u32, deg: usize) -> usize {
        let existing = self.slot_f.get(r);
        if existing != NONE {
            return existing as usize;
        }
        let id = self.nodes_f.len();
        let dist_off = self.dist_f.len() as u32;
        self.slot_f.insert(r, id as u32);
        self.nodes_f.push(RphastFwdNode {
            rank: r,
            dist_off,
            deg: deg as u16,
        });
        self.dist_f.resize(self.dist_f.len() + deg, INF);
        if TRACK_PARENTS {
            self.parent_f.resize(self.parent_f.len() + deg, FwdParent::EMPTY);
        }
        id
    }

    /// Runs the upward forward climb from `src` along its elimination-tree
    /// ancestors, returning `(w_sf, w_sb)`.
    fn climb_forward<const TRACK_PARENTS: bool>(
        &mut self,
        ctx: &RphastCtx<'_, '_>,
        src: &Snap,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<(f32, f32), SearchStopped> {
        let (tt, g, m, order) = (ctx.tt, ctx.g, ctx.m, ctx.order);
        let h = &*tt.topology;
        self.reset_forward();

        let es = src.edge;
        let (sf, sb) = (es * 2, es * 2 + 1);
        let w_sf = public_weight(g, m, sf);
        let w_sb = public_weight(g, m, sb);

        let mut chains = [NONE; 2];
        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            let v = g.head(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let r = h.rank[v as usize];
            let id = self.ensure_fwd_node::<TRACK_PARENTS>(r, arcs.len());
            let off = self.nodes_f[id].dist_off as usize;
            if cost < self.dist_f[off + port] {
                self.dist_f[off + port] = cost;
                if TRACK_PARENTS {
                    self.parent_f[off + port] = FwdParent {
                        from_rank: NONE,
                        w: 0.0,
                        from_in_port: 0,
                        from_out_port: idx as u16,
                        seg_idx: 0,
                    };
                }
            }
            chains[idx] = r;
        }
        if chains[0] != NONE && chains[0] == chains[1] {
            chains[1] = NONE;
        }
        self.prefetch.reset_session();
        let _ = prefetch_climb(tt, g, m, order, &chains, &[], &mut self.prefetch);

        let up_tables = DirArcTables::up(ctx.v1);

        loop {
            let x = chains[0].min(chains[1]);
            if x == NONE {
                break;
            }
            let next_p = h.parent[x as usize];
            let mut merged = false;
            for c in &mut chains {
                if *c == x {
                    *c = if merged { NONE } else { next_p };
                    merged = true;
                }
            }
            if chains[0] != NONE && chains[0] == chains[1] {
                chains[1] = NONE;
            }

            let f_id = self.slot_f.get(x);
            if f_id == NONE {
                continue;
            }
            if let Some(reason) = work.settle(*settled) {
                return Err(reason);
            }
            *settled += 1;

            let up_lo = ctx.v1.up_node_first[x as usize] as usize;
            let up_hi = ctx.v1.up_node_first[x as usize + 1] as usize;
            if up_lo >= up_hi {
                continue;
            }

            let v = order[x as usize];
            let arcs = g.out_arcs(v);
            let d = arcs.len();
            let f_lo = self.nodes_f[f_id as usize].dist_off as usize;

            self.out_f_tmp.clear();
            self.out_f_tmp.resize(d, INF);
            if TRACK_PARENTS {
                self.best_in_tmp.clear();
                self.best_in_tmp.resize(d, 0);
            }

            let use_q_mask = d <= 16;
            let q_mask = if use_q_mask { up_tables.collect_port_mask::<true>(up_lo, up_hi) } else { 0 };

            for p in 0..d {
                let df = self.dist_f[f_lo + p];
                if !df.is_finite() {
                    continue;
                }
                if use_q_mask {
                    m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| (q_mask & (1u16 << q)) != 0);
                } else {
                    m.turns_from(arcs[p] ^ 1, &mut self.turns);
                }
                for (q, &t) in self.turns.iter().enumerate() {
                    if t.is_finite() {
                        let c = df + t;
                        if c < self.out_f_tmp[q] {
                            self.out_f_tmp[q] = c;
                            if TRACK_PARENTS {
                                self.best_in_tmp[q] = p as u16;
                            }
                        }
                    }
                }
            }
            let loops = tt.loops_at(x);
            if !loops.is_empty() {
                for &le in loops {
                    let df = self.dist_f[f_lo + le.p as usize];
                    if df.is_finite() {
                        let c = df + le.w;
                        let q = le.q as usize;
                        if c < self.out_f_tmp[q] {
                            self.out_f_tmp[q] = c;
                            if TRACK_PARENTS {
                                self.best_in_tmp[q] = le.p;
                            }
                        }
                    }
                }
            }

            if !self.out_f_tmp.iter().any(|c| c.is_finite()) {
                continue;
            }

            up_tables.scan_arcs_each(
                h,
                x,
                up_lo,
                |_| Some(None),
                |y_id_cache, y, _idx, a, b, w_arc| {
                    let of = self.out_f_tmp[a];
                    if !of.is_finite() {
                        return;
                    }
                    let cand = of + w_arc;
                    if !cand.is_finite() {
                        return;
                    }
                    let y_id = match *y_id_cache {
                        Some(id) => id,
                        None => {
                            let id = self.ensure_fwd_node::<TRACK_PARENTS>(y, g.out_arcs(order[y as usize]).len());
                            *y_id_cache = Some(id);
                            id
                        }
                    };
                    let y_off = self.nodes_f[y_id].dist_off as usize;
                    if cand < self.dist_f[y_off + b] {
                        self.dist_f[y_off + b] = cand;
                        if TRACK_PARENTS {
                            self.parent_f[y_off + b] = FwdParent {
                                from_rank: x,
                                w: w_arc,
                                from_in_port: self.best_in_tmp[a],
                                from_out_port: a as u16,
                                seg_idx: 0,
                            };
                        }
                    }
                },
            );
        }

        Ok((w_sf, w_sb))
    }

    /// Runs the `SWTTCH02` upward forward climb from `src` in descending `pos` order
    /// (zero `.hier` `parent` reads, zero `Pool::order`, zero `.swmap` reads on hot nodes).
    fn climb_forward_v2<const TRACK_PARENTS: bool>(
        &mut self,
        ctx: &RphastCtxV2<'_, '_>,
        src: &Snap,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<Option<(f32, f32)>, SearchStopped> {
        let (tt, v2, g, m) = (ctx.tt, ctx.v2, ctx.g, ctx.m);
        let h = &*tt.topology;
        self.reset_forward();

        let es = src.edge;
        let (sf, sb) = (es * 2, es * 2 + 1);
        let w_sf = public_weight(g, m, sf);
        let w_sb = public_weight(g, m, sb);

        let mut chains1 = [0u32; 2];
        let mut seed_pos = [NONE; 2];
        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            let v = g.head(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let pos = v2.rank_to_pos(h.rank[v as usize]);
            let id = self.ensure_fwd_node::<TRACK_PARENTS>(pos, arcs.len());
            let off = self.nodes_f[id].dist_off as usize;
            if cost < self.dist_f[off + port] {
                self.dist_f[off + port] = cost;
                if TRACK_PARENTS {
                    self.parent_f[off + port] = FwdParent {
                        from_rank: NONE,
                        w: 0.0,
                        from_in_port: 0,
                        from_out_port: idx as u16,
                        seg_idx: 0,
                    };
                }
            }
            seed_pos[idx] = pos;
            chains1[idx] = pos + 1;
        }
        if chains1[0] != 0 && chains1[0] == chains1[1] {
            chains1[1] = 0;
        }
        self.prefetch.reset_session();
        let _ = prefetch_climb_v2(tt, v2, g, m, &seed_pos, &[], &mut self.prefetch);

        let mut cold_buf = std::mem::take(&mut self.cold_climb);
        let mut ok = true;

        loop {
            let x1 = chains1[0].max(chains1[1]);
            if x1 == 0 {
                break;
            }
            let x_pos = x1 - 1;

            let f_id = self.slot_f.get(x_pos);
            if f_id == NONE {
                let Some(par) = v2.record_parent_pos(x_pos) else {
                    ok = false;
                    break;
                };
                advance_pair_pos1(&mut chains1, x1, par);
                continue;
            }
            if let Some(reason) = work.settle(*settled) {
                self.cold_climb = cold_buf;
                return Err(reason);
            }
            *settled += 1;
            let f_lo = self.nodes_f[f_id as usize].dist_off as usize;
            let f_deg = self.nodes_f[f_id as usize].deg as usize;

            if v2.is_hot(x_pos) {
                let Some(rec) = v2.hot_climb(x_pos) else {
                    ok = false;
                    break;
                };
                advance_pair_pos1(&mut chains1, x1, rec.parent_pos);
                let d = rec.deg;
                if d != f_deg {
                    ok = false;
                    break;
                }
                if rec.tot_up == 0 {
                    continue;
                }
                let t_star = rec.t_star;
                self.out_f_tmp.clear();
                self.out_f_tmp.resize(d, INF);
                if TRACK_PARENTS {
                    self.best_in_tmp.clear();
                    self.best_in_tmp.resize(d, 0);
                }
                for p in 0..d {
                    let df = self.dist_f[f_lo + p];
                    if !df.is_finite() {
                        continue;
                    }
                    let row = &t_star[p * d..(p + 1) * d];
                    for (q, &t) in row.iter().enumerate() {
                        if t.is_finite() {
                            let c = df + t;
                            if c < self.out_f_tmp[q] {
                                self.out_f_tmp[q] = c;
                                if TRACK_PARENTS {
                                    self.best_in_tmp[q] = p as u16;
                                }
                            }
                        }
                    }
                }
                if !self.out_f_tmp.iter().any(|c| c.is_finite()) {
                    continue;
                }
                if rec
                    .scan_arcs::<true, (u32, Option<usize>), ()>(
                        |y_pos| Some((y_pos, None)),
                        |&mut (y_pos, ref mut y_id_cache), _idx, a, b, w_arc| {
                            if a >= d {
                                return Err(());
                            }
                            let of = self.out_f_tmp[a];
                            if !of.is_finite() {
                                return Ok(());
                            }
                            let cand = of + w_arc;
                            if !cand.is_finite() {
                                return Ok(());
                            }
                            let y_id = match *y_id_cache {
                                Some(id) => id,
                                None => {
                                    let deg_y = v2.record_deg(y_pos).ok_or(())?;
                                    let id = self.ensure_fwd_node::<TRACK_PARENTS>(y_pos, deg_y);
                                    *y_id_cache = Some(id);
                                    id
                                }
                            };
                            if b >= self.nodes_f[y_id].deg as usize {
                                return Err(());
                            }
                            let y_off = self.nodes_f[y_id].dist_off as usize;
                            if cand < self.dist_f[y_off + b] {
                                self.dist_f[y_off + b] = cand;
                                if TRACK_PARENTS {
                                    self.parent_f[y_off + b] = FwdParent {
                                        from_rank: x_pos,
                                        w: w_arc,
                                        from_in_port: self.best_in_tmp[a],
                                        from_out_port: a as u16,
                                        seg_idx: 0,
                                    };
                                }
                            }
                            Ok(())
                        },
                    )
                    .is_err()
                {
                    ok = false;
                    break;
                }
            } else {
                let Some(cold_rec) = v2.cold_climb(x_pos, &mut cold_buf) else {
                    ok = false;
                    break;
                };
                advance_pair_pos1(&mut chains1, x1, cold_rec.parent_pos);
                if (cold_rec.node_id as usize) >= g.n_nodes() {
                    ok = false;
                    break;
                }
                let arcs = g.out_arcs(cold_rec.node_id);
                let d = arcs.len();
                if d != cold_rec.deg || d != f_deg {
                    ok = false;
                    break;
                }
                if cold_rec.tot_up == 0 {
                    continue;
                }
                self.out_f_tmp.clear();
                self.out_f_tmp.resize(d, INF);
                if TRACK_PARENTS {
                    self.best_in_tmp.clear();
                    self.best_in_tmp.resize(d, 0);
                }
                let use_q_mask = d <= 16;
                let full_mask = if use_q_mask { ((1u32 << d) - 1) as u16 } else { 0 };
                let q_mask = if use_q_mask { cold_rec.collect_port_mask::<true>(full_mask) } else { 0 };
                for p in 0..d {
                    let df = self.dist_f[f_lo + p];
                    if !df.is_finite() {
                        continue;
                    }
                    if use_q_mask {
                        m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| (q_mask & (1u16 << q)) != 0);
                    } else {
                        m.turns_from(arcs[p] ^ 1, &mut self.turns);
                    }
                    for (q, &t) in self.turns.iter().enumerate() {
                        if t.is_finite() {
                            let c = df + t;
                            if c < self.out_f_tmp[q] {
                                self.out_f_tmp[q] = c;
                                if TRACK_PARENTS {
                                    self.best_in_tmp[q] = p as u16;
                                }
                            }
                        }
                    }
                }
                for &le in cold_rec.loops {
                    let p = le.p as usize;
                    let q = le.q as usize;
                    if p >= d || q >= d {
                        ok = false;
                        break;
                    }
                    let df = self.dist_f[f_lo + p];
                    if df.is_finite() {
                        let c = df + le.w;
                        if c < self.out_f_tmp[q] {
                            self.out_f_tmp[q] = c;
                            if TRACK_PARENTS {
                                self.best_in_tmp[q] = le.p;
                            }
                        }
                    }
                }
                if !ok {
                    break;
                }
                if !self.out_f_tmp.iter().any(|c| c.is_finite()) {
                    continue;
                }
                if cold_rec
                    .scan_arcs::<true, (u32, Option<usize>), ()>(
                        |y_pos| Some((y_pos, None)),
                        |&mut (y_pos, ref mut y_id_cache), _idx, a, b, w_arc| {
                            if a >= d {
                                return Err(());
                            }
                            let of = self.out_f_tmp[a];
                            if !of.is_finite() {
                                return Ok(());
                            }
                            let cand = of + w_arc;
                            if !cand.is_finite() {
                                return Ok(());
                            }
                            let y_id = match *y_id_cache {
                                Some(id) => id,
                                None => {
                                    let deg_y = v2.record_deg(y_pos).ok_or(())?;
                                    let id = self.ensure_fwd_node::<TRACK_PARENTS>(y_pos, deg_y);
                                    *y_id_cache = Some(id);
                                    id
                                }
                            };
                            if b >= self.nodes_f[y_id].deg as usize {
                                return Err(());
                            }
                            let y_off = self.nodes_f[y_id].dist_off as usize;
                            if cand < self.dist_f[y_off + b] {
                                self.dist_f[y_off + b] = cand;
                                if TRACK_PARENTS {
                                    self.parent_f[y_off + b] = FwdParent {
                                        from_rank: x_pos,
                                        w: w_arc,
                                        from_in_port: self.best_in_tmp[a],
                                        from_out_port: a as u16,
                                        seg_idx: 0,
                                    };
                                }
                            }
                            Ok(())
                        },
                    )
                    .is_err()
                {
                    ok = false;
                    break;
                }
            }
        }

        self.cold_climb = cold_buf;
        Ok(ok.then_some((w_sf, w_sb)))
    }

    /// Runs the `SWTTCH03` parametric upward forward climb from `src` in descending
    /// `pos` order, evaluating shortcut envelopes and loop overrides at `ctx.d`.
    fn climb_forward_v3<const TRACK_PARENTS: bool>(
        &mut self,
        ctx: &RphastCtxV3<'_, '_>,
        src: &Snap,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<Option<(f32, f32)>, SearchStopped> {
        let (tt, v3, g, m, d_param) = (ctx.tt, ctx.v3, ctx.g, ctx.m, ctx.d);
        let eval_mode = v3.eval_mode(d_param);
        let h = &*tt.topology;
        self.reset_forward();

        let es = src.edge;
        let (sf, sb) = (es * 2, es * 2 + 1);
        let w_sf = public_weight(g, m, sf);
        let w_sb = public_weight(g, m, sb);

        let mut chains1 = [0u32; 2];
        let mut seed_pos = [NONE; 2];
        for (idx, (de, w, share)) in [(sf, w_sf, 1.0 - src.frac), (sb, w_sb, src.frac)].into_iter().enumerate() {
            if !w.is_finite() {
                continue;
            }
            let cost = portion(w, share);
            let v = g.head(de);
            let arcs = g.out_arcs(v);
            let Some(port) = arcs.iter().position(|&a| a == de ^ 1) else {
                continue;
            };
            let Some(pos) = h.rank.get(v as usize).copied().and_then(|r| v3.rank_to_pos_checked(r)) else {
                return Ok(None);
            };
            let id = self.ensure_fwd_node::<TRACK_PARENTS>(pos, arcs.len());
            let off = self.nodes_f[id].dist_off as usize;
            if cost < self.dist_f[off + port] {
                self.dist_f[off + port] = cost;
                if TRACK_PARENTS {
                    self.parent_f[off + port] = FwdParent {
                        from_rank: NONE,
                        w: 0.0,
                        from_in_port: 0,
                        from_out_port: idx as u16,
                        seg_idx: 0,
                    };
                }
            }
            seed_pos[idx] = pos;
            chains1[idx] = pos + 1;
        }
        if chains1[0] != 0 && chains1[0] == chains1[1] {
            chains1[1] = 0;
        }
        self.prefetch.reset_session();
        let _ = prefetch_climb_v3(tt, v3, g, m, &seed_pos, &[], &mut self.prefetch);

        let mut cold_buf = std::mem::take(&mut self.cold_climb_v3);
        let mut hot_t_star = std::mem::take(&mut self.hot_t_star);
        let mut ok = true;

        loop {
            let x1 = chains1[0].max(chains1[1]);
            if x1 == 0 {
                break;
            }
            let x_pos = x1 - 1;

            let f_id = self.slot_f.get(x_pos);
            if f_id == NONE {
                let Some(par) = v3.record_parent_pos(x_pos) else {
                    ok = false;
                    break;
                };
                advance_pair_pos1(&mut chains1, x1, par);
                continue;
            }
            if let Some(reason) = work.settle(*settled) {
                self.cold_climb_v3 = cold_buf;
                self.hot_t_star = hot_t_star;
                return Err(reason);
            }
            *settled += 1;
            let f_lo = self.nodes_f[f_id as usize].dist_off as usize;
            let f_deg = self.nodes_f[f_id as usize].deg as usize;

            if v3.is_hot(x_pos) {
                let Some(rec) = v3.hot_climb_fast(x_pos) else {
                    ok = false;
                    break;
                };
                advance_pair_pos1(&mut chains1, x1, rec.parent_pos);
                let d = rec.deg;
                if d != f_deg {
                    ok = false;
                    break;
                }
                if rec.tot_up_entries == 0 {
                    continue;
                }
                let t_star: &[f32] = if rec.has_loops() {
                    if !rec.eval_loop_matrix_mode(d_param, eval_mode, &mut hot_t_star) {
                        ok = false;
                        break;
                    }
                    &hot_t_star
                } else {
                    rec.t_raw
                };
                self.out_f_tmp.clear();
                self.out_f_tmp.resize(d, INF);
                if TRACK_PARENTS {
                    self.best_in_tmp.clear();
                    self.best_in_tmp.resize(d, 0);
                }
                for p in 0..d {
                    let df = self.dist_f[f_lo + p];
                    if !df.is_finite() {
                        continue;
                    }
                    let row = &t_star[p * d..(p + 1) * d];
                    for (q, &t) in row.iter().enumerate() {
                        if t.is_nan() || t < 0.0 {
                            ok = false;
                            break;
                        }
                        if t < INF {
                            let c = df + t;
                            if c < self.out_f_tmp[q] {
                                self.out_f_tmp[q] = c;
                                if TRACK_PARENTS {
                                    self.best_in_tmp[q] = p as u16;
                                }
                            }
                        }
                    }
                    if !ok {
                        break;
                    }
                }
                if !ok {
                    break;
                }
                let mut active_mask = 0u64;
                let mut any_active = false;
                for (a, &c) in self.out_f_tmp.iter().enumerate() {
                    if c.is_finite() {
                        any_active = true;
                        if a < 64 {
                            active_mask |= 1u64 << a;
                        }
                    }
                }
                if !any_active {
                    continue;
                }
                let out_f_slice = std::mem::take(&mut self.out_f_tmp);
                struct RphastFwdSinkV3<'a, const TRACK_PARENTS: bool> {
                    q: &'a mut TurnTableRphastQuery,
                    v3: &'a V3Data,
                    x_pos: u32,
                }
                impl<const TRACK_PARENTS: bool> RelaxSink<usize, ()> for RphastFwdSinkV3<'_, TRACK_PARENTS> {
                    #[inline(always)]
                    fn on_relax(
                        &mut self,
                        y_id_cache: &mut Option<usize>,
                        y_pos: u32,
                        a: usize,
                        b: usize,
                        w_arc: f32,
                        cand: f32,
                        seg_rel: usize,
                    ) -> Result<(), ()> {
                        let y_id = match *y_id_cache {
                            Some(id) => id,
                            None => {
                                let existing = self.q.slot_f.get(y_pos);
                                let id = if existing != NONE {
                                    existing as usize
                                } else {
                                    let deg_y = self.v3.record_deg(y_pos).ok_or(())?;
                                    self.q.ensure_fwd_node::<TRACK_PARENTS>(y_pos, deg_y)
                                };
                                *y_id_cache = Some(id);
                                id
                            }
                        };
                        if b >= self.q.nodes_f[y_id].deg as usize {
                            return Err(());
                        }
                        let y_off = self.q.nodes_f[y_id].dist_off as usize;
                        if cand < self.q.dist_f[y_off + b] {
                            self.q.dist_f[y_off + b] = cand;
                            if TRACK_PARENTS {
                                self.q.parent_f[y_off + b] = FwdParent {
                                    from_rank: self.x_pos,
                                    w: w_arc,
                                    from_in_port: self.q.best_in_tmp[a],
                                    from_out_port: a as u16,
                                    seg_idx: seg_rel as u16,
                                };
                            }
                        }
                        Ok(())
                    }
                }
                let mut sink = RphastFwdSinkV3::<TRACK_PARENTS> { q: self, v3, x_pos };
                let scan_res = rec.scan_arcs_relax::<true, false, usize, ()>(d_param, eval_mode, 0, &out_f_slice, 0.0, INF, active_mask, || (), &mut sink);
                self.out_f_tmp = out_f_slice;
                if scan_res.is_err() {
                    ok = false;
                    break;
                }
            } else {
                let Some(cold_rec) = v3.cold_climb(x_pos, &mut cold_buf) else {
                    ok = false;
                    break;
                };
                advance_pair_pos1(&mut chains1, x1, cold_rec.parent_pos);
                if (cold_rec.node_id as usize) >= g.n_nodes() {
                    ok = false;
                    break;
                }
                let arcs = g.out_arcs(cold_rec.node_id);
                let d = arcs.len();
                if d != cold_rec.deg || d != f_deg {
                    ok = false;
                    break;
                }
                if cold_rec.tot_up_entries == 0 {
                    continue;
                }
                self.out_f_tmp.clear();
                self.out_f_tmp.resize(d, INF);
                if TRACK_PARENTS {
                    self.best_in_tmp.clear();
                    self.best_in_tmp.resize(d, 0);
                }
                let use_q_mask = d <= 16;
                let full_mask = if use_q_mask { ((1u32 << d) - 1) as u16 } else { 0 };
                let q_mask = if use_q_mask { cold_rec.collect_port_mask::<true>(full_mask) } else { 0 };
                for p in 0..d {
                    let df = self.dist_f[f_lo + p];
                    if !df.is_finite() {
                        continue;
                    }
                    if use_q_mask {
                        m.turns_from_allowed(arcs[p] ^ 1, &mut self.turns, |q, _| (q_mask & (1u16 << q)) != 0);
                    } else {
                        m.turns_from(arcs[p] ^ 1, &mut self.turns);
                    }
                    for (q, &t) in self.turns.iter().enumerate() {
                        if t.is_finite() {
                            let c = df + t;
                            if c < self.out_f_tmp[q] {
                                self.out_f_tmp[q] = c;
                                if TRACK_PARENTS {
                                    self.best_in_tmp[q] = p as u16;
                                }
                            }
                        }
                    }
                }
                for l in cold_rec.loops {
                    let p = l.p as usize;
                    let q = l.q as usize;
                    if p >= d || q >= d {
                        ok = false;
                        break;
                    }
                    let df = self.dist_f[f_lo + p];
                    if df.is_finite() {
                        let s0 = l.seg_start as usize;
                        let s1 = s0 + usize::from(l.seg_len);
                        let (lw, _) = eval_entry_mode(&cold_rec.loop_segs[s0..s1], d_param, eval_mode);
                        if !lw.is_finite() || lw < 0.0 {
                            ok = false;
                            break;
                        }
                        let c = df + lw;
                        if c < self.out_f_tmp[q] {
                            self.out_f_tmp[q] = c;
                            if TRACK_PARENTS {
                                self.best_in_tmp[q] = l.p;
                            }
                        }
                    }
                }
                if !ok {
                    break;
                }
                let mut active_mask = 0u64;
                let mut any_active = false;
                for (a, &c) in self.out_f_tmp.iter().enumerate() {
                    if c.is_finite() {
                        any_active = true;
                        if a < 64 {
                            active_mask |= 1u64 << a;
                        }
                    }
                }
                if !any_active {
                    continue;
                }
                if cold_rec
                    .scan_arcs_filtered::<true, true, (u32, Option<usize>), ()>(
                        d_param,
                        eval_mode,
                        active_mask,
                        || (),
                        |y_pos| Some((y_pos, None)),
                        |&mut (y_pos, ref mut y_id_cache), a, b, w_arc, seg_rel, _seg_flat| {
                            if a >= d {
                                return Err(());
                            }
                            let of = self.out_f_tmp[a];
                            if of >= INF {
                                return Ok(());
                            }
                            let cand = of + w_arc;
                            if cand >= INF {
                                return Ok(());
                            }
                            let y_id = match *y_id_cache {
                                Some(id) => id,
                                None => {
                                    let deg_y = v3.record_deg(y_pos).ok_or(())?;
                                    let id = self.ensure_fwd_node::<TRACK_PARENTS>(y_pos, deg_y);
                                    *y_id_cache = Some(id);
                                    id
                                }
                            };
                            if b >= self.nodes_f[y_id].deg as usize {
                                return Err(());
                            }
                            let y_off = self.nodes_f[y_id].dist_off as usize;
                            if cand < self.dist_f[y_off + b] {
                                self.dist_f[y_off + b] = cand;
                                if TRACK_PARENTS {
                                    self.parent_f[y_off + b] = FwdParent {
                                        from_rank: x_pos,
                                        w: w_arc,
                                        from_in_port: self.best_in_tmp[a],
                                        from_out_port: a as u16,
                                        seg_idx: seg_rel as u16,
                                    };
                                }
                            }
                            Ok(())
                        },
                    )
                    .is_err()
                {
                    ok = false;
                    break;
                }
            }
        }

        self.cold_climb_v3 = cold_buf;
        self.hot_t_star = hot_t_star;
        Ok(ok.then_some((w_sf, w_sb)))
    }

    /// Runs the descending-rank linear downward sweep over `sel` using the
    /// forward climb results in `self.nodes_f` / `self.dist_f`.
    /// Returns `Ok(false)` if any forward slot's degree disagrees with `sel`.
    fn sweep_down<const TRACK_PARENTS: bool>(
        &mut self,
        sel: &TurnTableTargetSelection,
        work: &mut WorkBatch<'_>,
        settled: &mut usize,
    ) -> Result<bool, SearchStopped> {
        let k = sel.ranks.len();
        let total_ports = *sel.port_off.last().unwrap_or(&0) as usize;
        self.dist_in.clear();
        self.dist_in.resize(total_ports, INF);
        self.dist_out.clear();
        self.dist_out.resize(total_ports, INF);
        self.node_seeded.clear();
        self.node_seeded.resize(k, false);
        if TRACK_PARENTS {
            self.down_parent_edge.clear();
            self.down_parent_edge.resize(total_ports, NONE);
            self.best_in_port.clear();
            self.best_in_port.resize(total_ports, 0);
        }

        let mut min_active = k;
        for slot in &self.nodes_f {
            let pos = sel.rank_pos.get(slot.rank);
            if pos == NONE {
                continue;
            }
            let idx = pos as usize;
            let p_lo = sel.port_off[idx] as usize;
            let p_hi = sel.port_off[idx + 1] as usize;
            let f_lo = slot.dist_off as usize;
            let n_ports = p_hi - p_lo;
            if n_ports != slot.deg as usize || f_lo + n_ports > self.dist_f.len() {
                return Ok(false);
            }
            let mut any = false;
            for p in 0..n_ports {
                let df = self.dist_f[f_lo + p];
                if df.is_finite() {
                    self.dist_in[p_lo + p] = df;
                    any = true;
                }
            }
            if any {
                self.node_seeded[idx] = true;
                if idx < min_active {
                    min_active = idx;
                }
            }
        }

        if min_active >= k {
            return Ok(true);
        }

        let first_edge = &sel.first_edge;
        let edge_src = &sel.edge_src_port;
        let edge_dst = &sel.edge_dst_port;
        let edge_w = &sel.edge_weight;
        let first_turn = &sel.first_turn;
        let turn_in = &sel.turn_in_port;
        let turn_out = &sel.turn_out_port;
        let turn_w = &sel.turn_weight;

        for i in min_active..k {
            let mut active = self.node_seeded[i];
            let e_lo = first_edge[i] as usize;
            let e_hi = first_edge[i + 1] as usize;
            for e in e_lo..e_hi {
                let d_from = self.dist_out[edge_src[e] as usize];
                if d_from < INF {
                    let cand = d_from + edge_w[e];
                    let dst = edge_dst[e] as usize;
                    if cand < self.dist_in[dst] {
                        self.dist_in[dst] = cand;
                        if TRACK_PARENTS {
                            self.down_parent_edge[dst] = e as u32;
                        }
                    }
                    active = true;
                }
            }
            if !active {
                continue;
            }
            if TRACK_PARENTS {
                if let Some(reason) = work.settle(*settled) {
                    return Err(reason);
                }
                *settled += 1;
            }
            let t_lo = first_turn[i] as usize;
            let t_hi = first_turn[i + 1] as usize;
            for t in t_lo..t_hi {
                let in_p = turn_in[t] as usize;
                let di = self.dist_in[in_p];
                if di < INF {
                    let cand = di + turn_w[t];
                    let out_p = turn_out[t] as usize;
                    if cand < self.dist_out[out_p] {
                        self.dist_out[out_p] = cand;
                        if TRACK_PARENTS {
                            self.best_in_port[out_p] = in_p as u32;
                        }
                    }
                }
            }
        }
        Ok(true)
    }

    /// Computes exact public-network 1-junction-turn shortest-path costs from
    /// `src` to all targets in `sel` without unpacking paths.
    ///
    /// Strictly public-network only: does not evaluate multi-edge via-bans or
    /// car ends-only areas, returning `INF` for any ineligible ends-only snap.
    pub fn one_to_many_costs(&mut self, tt: &TurnTable, g: &Graph, m: &Metric, sel: &TurnTableTargetSelection, src: &Snap, out: &mut [f32]) {
        assert_eq!(out.len(), sel.n_targets());
        if sel.targets.is_empty() {
            return;
        }
        if !snap_eligible(g, m, src) || !selection_matches(sel, tt, m) {
            out.fill(INF);
            return;
        }
        let control = SearchControl::unlimited();
        let mut work = control.batch();
        let mut settled = 0usize;
        let (w_sf, w_sb) = match &tt.repr {
            TurnTableRepr::V1(v1) => {
                if tt.down.is_none() {
                    out.fill(INF);
                    return;
                }
                let ctx = RphastCtx {
                    tt,
                    v1,
                    g,
                    m,
                    order: tt.order(),
                };
                self.climb_forward::<false>(&ctx, src, &mut work, &mut settled)
                    .expect("uncontrolled query never stops")
            }
            TurnTableRepr::V2(v2) => {
                let ctx = RphastCtxV2 { tt, v2, g, m };
                let Some(pair) = self
                    .climb_forward_v2::<false>(&ctx, src, &mut work, &mut settled)
                    .expect("uncontrolled query never stops")
                else {
                    out.fill(INF);
                    return;
                };
                pair
            }
            TurnTableRepr::V3(v3) => {
                let ctx = RphastCtxV3 {
                    tt,
                    v3,
                    g,
                    m,
                    d: m.p.distance_influence,
                };
                let Some(pair) = self
                    .climb_forward_v3::<false>(&ctx, src, &mut work, &mut settled)
                    .expect("uncontrolled query never stops")
                else {
                    out.fill(INF);
                    return;
                };
                pair
            }
        };
        if !self.sweep_down::<false>(sel, &mut work, &mut settled).expect("uncontrolled query never stops") {
            drop(work);
            out.fill(INF);
            return;
        }
        drop(work);

        for (spec, cell) in sel.targets.iter().zip(out.iter_mut()) {
            if !spec.eligible {
                *cell = INF;
                continue;
            }
            let (mut best, _) = same_edge_candidate(src, &spec.snap, w_sf, w_sb);
            if let Some(end) = spec.fwd {
                let d = self.dist_out[end.flat_port as usize];
                if d.is_finite() {
                    best = best.min(d + end.cost);
                }
            }
            if let Some(end) = spec.bwd {
                let d = self.dist_out[end.flat_port as usize];
                if d.is_finite() {
                    best = best.min(d + end.cost);
                }
            }
            *cell = best;
        }
    }

    /// Computes the row-major `M × N` exact public-network 1-junction-turn cost
    /// matrix from `srcs` to `sel` without unpacking paths (returns `INF` for
    /// ineligible ends-only car snaps).
    pub fn many_to_many_costs(&mut self, tt: &TurnTable, g: &Graph, m: &Metric, sel: &TurnTableTargetSelection, srcs: &[Snap]) -> Vec<f32> {
        let n = sel.n_targets();
        let mut out = vec![INF; srcs.len() * n];
        if n == 0 {
            return out;
        }
        for (row, src) in srcs.iter().enumerate() {
            self.one_to_many_costs(tt, g, m, sel, src, &mut out[row * n..(row + 1) * n]);
        }
        out
    }

    /// Computes exact, unpacked, via-ban-verified `(cost, distance, duration)`
    /// cells from `src` to every target in `sel`.
    #[allow(clippy::too_many_arguments)]
    pub fn one_to_many(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        sel: &TurnTableTargetSelection,
        src: &Snap,
        control: &SearchControl,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        if !selection_matches(sel, tt, m) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }
        self.unpack_cache.clear();
        let use_cache = sel.targets.len() >= 4;
        let res = match &tt.repr {
            TurnTableRepr::V1(v1) => {
                if tt.down.is_none() {
                    out.fill(MatrixCell::Fallback(Outcome::Ineligible));
                    return Ok(0);
                }
                let ctx = RphastCtx {
                    tt,
                    v1,
                    g,
                    m,
                    order: tt.order(),
                };
                self.one_to_many_inner(&ctx, sel, src, control, use_cache, out)
            }
            TurnTableRepr::V2(v2) => {
                let ctx = RphastCtxV2 { tt, v2, g, m };
                self.one_to_many_v2_inner(&ctx, sel, src, control, use_cache, out)
            }
            TurnTableRepr::V3(v3) => {
                let ctx = RphastCtxV3 {
                    tt,
                    v3,
                    g,
                    m,
                    d: m.p.distance_influence,
                };
                self.one_to_many_v3_inner(&ctx, sel, src, control, use_cache, out)
            }
        };
        self.unpack_cache.clear();
        res
    }

    fn one_to_many_inner(
        &mut self,
        ctx: &RphastCtx<'_, '_>,
        sel: &TurnTableTargetSelection,
        src: &Snap,
        control: &SearchControl,
        use_cache: bool,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let (tt, g, m, order) = (ctx.tt, ctx.g, ctx.m, ctx.order);
        assert_eq!(out.len(), sel.n_targets());
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        if sel.targets.is_empty() {
            return Ok(0);
        }
        if !snap_eligible(g, m, src) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }

        let unpack_ctx = UnpackCtx::new(tt, g, m, order);
        let (sf, sb) = (src.edge * 2, src.edge * 2 + 1);
        let mut settled = 0usize;
        let mut work = control.batch();
        let (w_sf, w_sb) = self.climb_forward::<true>(ctx, src, &mut work, &mut settled)?;
        if !self.sweep_down::<true>(sel, &mut work, &mut settled)? {
            drop(work);
            out.fill(MatrixCell::Fallback(Outcome::UnpackFallback));
            return Ok(settled);
        }
        drop(work);

        for (spec, cell) in sel.targets.iter().zip(out.iter_mut()) {
            if control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            if !spec.eligible {
                *cell = MatrixCell::Fallback(Outcome::Ineligible);
                continue;
            }
            let (mut best, mut same_edge_de) = same_edge_candidate(src, &spec.snap, w_sf, w_sb);
            let mut best_end: Option<TargetEnd> = None;

            for end in [spec.fwd, spec.bwd].into_iter().flatten() {
                let d = self.dist_out[end.flat_port as usize];
                if d.is_finite() {
                    let cand = d + end.cost;
                    if cand < best {
                        best = cand;
                        same_edge_de = None;
                        best_end = Some(end);
                    }
                }
            }

            if let Some(de) = same_edge_de {
                *cell = same_edge_cell(g, m, src, &spec.snap, de, best);
                continue;
            }
            let Some(end) = best_end else {
                *cell = if m.is_car() && !crate::car::Ends::of(m, src.edge, spec.snap.edge).is_empty() {
                    MatrixCell::Fallback(Outcome::NoPublicRoute)
                } else {
                    MatrixCell::Unreachable
                };
                continue;
            };

            // Reconstruct downward chain from `end` up to the meeting peak.
            self.bwd_chain.clear();
            let mut cur_node = end.node as usize;
            let mut cur_out_local = end.local_port;
            let (meet_rank, meet_in, meet_out) = loop {
                let p_off = sel.port_off[cur_node] as usize;
                let out_flat = p_off + cur_out_local as usize;
                let in_flat = self.best_in_port[out_flat] as usize;
                let cur_in_local = (in_flat - p_off) as u16;
                let edge_idx = self.down_parent_edge[in_flat];
                if edge_idx == NONE {
                    break (sel.ranks[cur_node], cur_in_local, cur_out_local);
                }
                let e = edge_idx as usize;
                let from_node = sel.edge_from_node[e] as usize;
                let from_out_local = (sel.edge_src_port[e] - sel.port_off[from_node]) as u16;
                self.bwd_chain.push(ShortcutStep {
                    u: sel.ranks[from_node],
                    v: sel.ranks[cur_node],
                    out_port: from_out_local,
                    in_port: cur_in_local,
                    w: sel.edge_weight[e],
                    turn_in_u: 0,
                    turn_out_v: cur_out_local,
                    seg_idx: 0,
                });
                cur_node = from_node;
                cur_out_local = from_out_local;
            };
            self.bwd_chain.reverse();

            // Reconstruct upward chain from the meeting peak down to `src`.
            let start_de = reconstruct_fwd_chain(meet_rank, meet_in, sf, sb, &self.parent_f, &mut self.fwd_chain, |r| {
                let id = self.slot_f.get(r) as usize;
                self.nodes_f[id].dist_off as usize
            });

            *cell = unpack_and_verify(
                &unpack_ctx,
                UnpackTarget {
                    src,
                    dst: &spec.snap,
                    start_de,
                    end_de: end.de,
                    meet_rank,
                    meet_in,
                    meet_out,
                    cch_cost: best,
                },
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        Ok(settled)
    }

    fn one_to_many_v2_inner(
        &mut self,
        ctx: &RphastCtxV2<'_, '_>,
        sel: &TurnTableTargetSelection,
        src: &Snap,
        control: &SearchControl,
        use_cache: bool,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let (v2, g, m) = (ctx.v2, ctx.g, ctx.m);
        assert_eq!(out.len(), sel.n_targets());
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        if sel.targets.is_empty() {
            return Ok(0);
        }
        if !snap_eligible(g, m, src) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }

        let unpack_ctx = UnpackCtxV2::new(v2, g, m);
        let (sf, sb) = (src.edge * 2, src.edge * 2 + 1);
        let mut settled = 0usize;
        let mut work = control.batch();
        let Some((w_sf, w_sb)) = self.climb_forward_v2::<true>(ctx, src, &mut work, &mut settled)? else {
            drop(work);
            out.fill(MatrixCell::Fallback(Outcome::UnpackFallback));
            return Ok(settled);
        };
        if !self.sweep_down::<true>(sel, &mut work, &mut settled)? {
            drop(work);
            out.fill(MatrixCell::Fallback(Outcome::UnpackFallback));
            return Ok(settled);
        }
        drop(work);

        for (spec, cell) in sel.targets.iter().zip(out.iter_mut()) {
            if control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            if !spec.eligible {
                *cell = MatrixCell::Fallback(Outcome::Ineligible);
                continue;
            }
            let (mut best, mut same_edge_de) = same_edge_candidate(src, &spec.snap, w_sf, w_sb);
            let mut best_end: Option<TargetEnd> = None;

            for end in [spec.fwd, spec.bwd].into_iter().flatten() {
                let d = self.dist_out[end.flat_port as usize];
                if d.is_finite() {
                    let cand = d + end.cost;
                    if cand < best {
                        best = cand;
                        same_edge_de = None;
                        best_end = Some(end);
                    }
                }
            }

            if let Some(de) = same_edge_de {
                *cell = same_edge_cell(g, m, src, &spec.snap, de, best);
                continue;
            }
            let Some(end) = best_end else {
                *cell = if m.is_car() && !crate::car::Ends::of(m, src.edge, spec.snap.edge).is_empty() {
                    MatrixCell::Fallback(Outcome::NoPublicRoute)
                } else {
                    MatrixCell::Unreachable
                };
                continue;
            };

            // Reconstruct downward chain from `end` up to the meeting peak (`pos`-space).
            self.bwd_chain.clear();
            let mut cur_node = end.node as usize;
            let mut cur_out_local = end.local_port;
            let (meet_pos, meet_in, meet_out) = loop {
                let p_off = sel.port_off[cur_node] as usize;
                let out_flat = p_off + cur_out_local as usize;
                let in_flat = self.best_in_port[out_flat] as usize;
                let cur_in_local = (in_flat - p_off) as u16;
                let edge_idx = self.down_parent_edge[in_flat];
                if edge_idx == NONE {
                    break (sel.ranks[cur_node], cur_in_local, cur_out_local);
                }
                let e = edge_idx as usize;
                let from_node = sel.edge_from_node[e] as usize;
                let from_out_local = (sel.edge_src_port[e] - sel.port_off[from_node]) as u16;
                self.bwd_chain.push(ShortcutStep {
                    u: sel.ranks[from_node],
                    v: sel.ranks[cur_node],
                    out_port: from_out_local,
                    in_port: cur_in_local,
                    w: sel.edge_weight[e],
                    turn_in_u: 0,
                    turn_out_v: cur_out_local,
                    seg_idx: 0,
                });
                cur_node = from_node;
                cur_out_local = from_out_local;
            };
            self.bwd_chain.reverse();

            let start_de = reconstruct_fwd_chain(meet_pos, meet_in, sf, sb, &self.parent_f, &mut self.fwd_chain, |pos| {
                let id = self.slot_f.get(pos) as usize;
                self.nodes_f[id].dist_off as usize
            });

            *cell = unpack_and_verify_v2(
                &unpack_ctx,
                UnpackTarget {
                    src,
                    dst: &spec.snap,
                    start_de,
                    end_de: end.de,
                    meet_rank: meet_pos,
                    meet_in,
                    meet_out,
                    cch_cost: best,
                },
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        Ok(settled)
    }

    fn one_to_many_v3_inner(
        &mut self,
        ctx: &RphastCtxV3<'_, '_>,
        sel: &TurnTableTargetSelection,
        src: &Snap,
        control: &SearchControl,
        use_cache: bool,
        out: &mut [MatrixCell],
    ) -> Result<usize, SearchStopped> {
        let (v3, g, m, d) = (ctx.v3, ctx.g, ctx.m, ctx.d);
        assert_eq!(out.len(), sel.n_targets());
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        if sel.targets.is_empty() {
            return Ok(0);
        }
        if !snap_eligible(g, m, src) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok(0);
        }

        let unpack_ctx = UnpackCtxV3::new(v3, g, m, d);
        let (sf, sb) = (src.edge * 2, src.edge * 2 + 1);
        let mut settled = 0usize;
        let mut work = control.batch();
        let Some((w_sf, w_sb)) = self.climb_forward_v3::<true>(ctx, src, &mut work, &mut settled)? else {
            drop(work);
            out.fill(MatrixCell::Fallback(Outcome::UnpackFallback));
            return Ok(settled);
        };
        if !self.sweep_down::<true>(sel, &mut work, &mut settled)? {
            drop(work);
            out.fill(MatrixCell::Fallback(Outcome::UnpackFallback));
            return Ok(settled);
        }
        drop(work);

        for (spec, cell) in sel.targets.iter().zip(out.iter_mut()) {
            if control.is_cancelled() {
                return Err(SearchStopped::Cancelled);
            }
            if !spec.eligible {
                *cell = MatrixCell::Fallback(Outcome::Ineligible);
                continue;
            }
            let (mut best, mut same_edge_de) = same_edge_candidate(src, &spec.snap, w_sf, w_sb);
            let mut best_end: Option<TargetEnd> = None;

            for end in [spec.fwd, spec.bwd].into_iter().flatten() {
                let d_out = self.dist_out[end.flat_port as usize];
                if d_out.is_finite() {
                    let cand = d_out + end.cost;
                    if cand < best {
                        best = cand;
                        same_edge_de = None;
                        best_end = Some(end);
                    }
                }
            }

            if let Some(de) = same_edge_de {
                *cell = same_edge_cell(g, m, src, &spec.snap, de, best);
                continue;
            }
            let Some(end) = best_end else {
                *cell = MatrixCell::Unreachable;
                continue;
            };

            // Reconstruct downward chain from `end` up to the meeting peak (`pos`-space).
            self.bwd_chain.clear();
            let mut cur_node = end.node as usize;
            let mut cur_out_local = end.local_port;
            let (meet_pos, meet_in, meet_out) = loop {
                let p_off = sel.port_off[cur_node] as usize;
                let out_flat = p_off + cur_out_local as usize;
                let in_flat = self.best_in_port[out_flat] as usize;
                let cur_in_local = (in_flat - p_off) as u16;
                let edge_idx = self.down_parent_edge[in_flat];
                if edge_idx == NONE {
                    break (sel.ranks[cur_node], cur_in_local, cur_out_local);
                }
                let e = edge_idx as usize;
                let from_node = sel.edge_from_node[e] as usize;
                let from_out_local = (sel.edge_src_port[e] - sel.port_off[from_node]) as u16;
                self.bwd_chain.push(ShortcutStep {
                    u: sel.ranks[from_node],
                    v: sel.ranks[cur_node],
                    out_port: from_out_local,
                    in_port: cur_in_local,
                    w: sel.edge_weight[e],
                    turn_in_u: 0,
                    turn_out_v: cur_out_local,
                    seg_idx: sel.edge_seg_idx[e],
                });
                cur_node = from_node;
                cur_out_local = from_out_local;
            };
            self.bwd_chain.reverse();

            let start_de = reconstruct_fwd_chain(meet_pos, meet_in, sf, sb, &self.parent_f, &mut self.fwd_chain, |pos| {
                let id = self.slot_f.get(pos) as usize;
                self.nodes_f[id].dist_off as usize
            });

            *cell = unpack_and_verify_v3(
                &unpack_ctx,
                UnpackTarget {
                    src,
                    dst: &spec.snap,
                    start_de,
                    end_de: end.de,
                    meet_rank: meet_pos,
                    meet_in,
                    meet_out,
                    cch_cost: best,
                },
                &self.fwd_chain,
                &self.bwd_chain,
                use_cache.then_some(&mut self.unpack_cache),
                &mut self.des,
            );
        }

        Ok(settled)
    }

    /// Computes the row-major `M × N` exact, unpacked, via-ban-verified matrix
    /// from `srcs` to `sel`, returning `(cells, total_settled)`.
    pub fn many_to_many(
        &mut self,
        tt: &TurnTable,
        g: &Graph,
        m: &Metric,
        sel: &TurnTableTargetSelection,
        srcs: &[Snap],
        control: &SearchControl,
    ) -> Result<(Vec<MatrixCell>, usize), SearchStopped> {
        if let Some(reason) = control.stop(0) {
            return Err(reason);
        }
        let n = sel.n_targets();
        let mut out = vec![MatrixCell::Unreachable; srcs.len() * n];
        let mut total_settled = 0usize;
        if n == 0 {
            return Ok((out, 0));
        }
        if !selection_matches(sel, tt, m) {
            out.fill(MatrixCell::Fallback(Outcome::Ineligible));
            return Ok((out, 0));
        }
        self.unpack_cache.clear();
        let use_cache = srcs.len().saturating_mul(n) >= 4;
        let res = match &tt.repr {
            TurnTableRepr::V1(v1) => {
                if tt.down.is_none() {
                    out.fill(MatrixCell::Fallback(Outcome::Ineligible));
                    return Ok((out, 0));
                }
                let ctx = RphastCtx {
                    tt,
                    v1,
                    g,
                    m,
                    order: tt.order(),
                };
                (|| {
                    for (row, src) in srcs.iter().enumerate() {
                        let mut row_control = control.clone();
                        if row_control.max_settled < crate::search::MAX_SETTLED {
                            row_control.max_settled = row_control.max_settled.saturating_sub(total_settled);
                        }
                        total_settled += self.one_to_many_inner(&ctx, sel, src, &row_control, use_cache, &mut out[row * n..(row + 1) * n])?;
                    }
                    Ok((out, total_settled))
                })()
            }
            TurnTableRepr::V2(v2) => {
                let ctx = RphastCtxV2 { tt, v2, g, m };
                (|| {
                    for (row, src) in srcs.iter().enumerate() {
                        let mut row_control = control.clone();
                        if row_control.max_settled < crate::search::MAX_SETTLED {
                            row_control.max_settled = row_control.max_settled.saturating_sub(total_settled);
                        }
                        total_settled += self.one_to_many_v2_inner(&ctx, sel, src, &row_control, use_cache, &mut out[row * n..(row + 1) * n])?;
                    }
                    Ok((out, total_settled))
                })()
            }
            TurnTableRepr::V3(v3) => {
                let ctx = RphastCtxV3 {
                    tt,
                    v3,
                    g,
                    m,
                    d: m.p.distance_influence,
                };
                (|| {
                    for (row, src) in srcs.iter().enumerate() {
                        let mut row_control = control.clone();
                        if row_control.max_settled < crate::search::MAX_SETTLED {
                            row_control.max_settled = row_control.max_settled.saturating_sub(total_settled);
                        }
                        total_settled += self.one_to_many_v3_inner(&ctx, sel, src, &row_control, use_cache, &mut out[row * n..(row + 1) * n])?;
                    }
                    Ok((out, total_settled))
                })()
            }
        };
        self.unpack_cache.clear();
        res
    }
}

#[inline]
fn advance_pair_pos1(chains: &mut [u32; 2], x1: u32, parent_pos: u32) {
    let next_p1 = if parent_pos == NONE { 0 } else { parent_pos + 1 };
    let mut merged = false;
    for c in chains.iter_mut() {
        if *c == x1 {
            *c = if merged { 0 } else { next_p1 };
            merged = true;
        }
    }
    if chains[0] != 0 && chains[0] == chains[1] {
        chains[1] = 0;
    }
}

enum PackScanErr {
    Stopped(SearchStopped),
    Corrupt,
}

struct PackDownEdgesV3 {
    src_port: Vec<u32>,
    dst_port: Vec<u32>,
    weight: Vec<f32>,
    seg_idx: Vec<u16>,
    from_node: Vec<u32>,
}

impl PackDownEdgesV3 {
    fn with_capacity(cap: usize) -> Self {
        Self {
            src_port: Vec::with_capacity(cap),
            dst_port: Vec::with_capacity(cap),
            weight: Vec::with_capacity(cap),
            seg_idx: Vec::with_capacity(cap),
            from_node: Vec::with_capacity(cap),
        }
    }

    #[cold]
    #[inline(never)]
    fn reserve_all(&mut self, additional: usize) {
        self.src_port.reserve(additional);
        self.dst_port.reserve(additional);
        self.weight.reserve(additional);
        self.seg_idx.reserve(additional);
        self.from_node.reserve(additional);
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn pack_hot_down_v3(
    rec: &HotClimbFastV3<'_>,
    x_pos: u32,
    node_idx: usize,
    dst_base: u32,
    dst_deg: usize,
    d: f32,
    eval_mode: EvalMode,
    rank_pos: &RankMap,
    port_off: &[u32],
    needed_out: &mut [bool],
    edges: &mut PackDownEdgesV3,
    work: &mut WorkBatch<'_>,
    settled: &mut usize,
) -> Result<(), PackScanErr> {
    if edges.src_port.capacity() - edges.src_port.len() < rec.tot_dn_entries {
        edges.reserve_all(rec.tot_dn_entries);
    }
    if let Some((seg_lens, true)) = rec.fast_dir_seg_lens::<false>() {
        if eval_mode == EvalMode::DMin {
            pack_hot_down_v3_dmin(
                rec, seg_lens, x_pos, node_idx, dst_base, dst_deg, d, rank_pos, port_off, needed_out, edges, work, settled,
            )
        } else {
            pack_hot_down_v3_general(
                rec, seg_lens, x_pos, node_idx, dst_base, dst_deg, d, eval_mode, rank_pos, port_off, needed_out, edges, work, settled,
            )
        }
    } else {
        pack_hot_down_v3_slow(
            rec, node_idx, dst_base, dst_deg, d, eval_mode, rank_pos, port_off, needed_out, edges, work, settled,
        )
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn pack_hot_down_v3_dmin(
    rec: &HotClimbFastV3<'_>,
    seg_lens: &[u8],
    x_pos: u32,
    node_idx: usize,
    dst_base: u32,
    dst_deg: usize,
    d: f32,
    rank_pos: &RankMap,
    port_off: &[u32],
    needed_out: &mut [bool],
    edges: &mut PackDownEdgesV3,
    work: &mut WorkBatch<'_>,
    settled: &mut usize,
) -> Result<(), PackScanErr> {
    static ONE_SEG_SENTINEL: [u8; 1] = [1];
    let ports = rec.down_ports;
    let segs = rec.down_segs;
    let sl_len = seg_lens.len();
    let sl_slice = if sl_len == 0 { &ONE_SEG_SENTINEL[..] } else { seg_lens };
    let sl_last = sl_slice.len() - 1;
    let mut sl_cur = 0usize;
    let mut seg_cur = 0usize;
    let mut e_idx = 0usize;
    let mut e_seen = 0usize;

    for (&y_pos, &b_len) in rec.up_head_pos.iter().zip(rec.arc_lens) {
        let cnt = usize::from(b_len >> 4);
        if cnt == 0 {
            continue;
        }
        if y_pos >= x_pos {
            return Err(PackScanErr::Corrupt);
        }
        let next_e = e_idx + cnt;
        if next_e > ports.len() {
            return Err(PackScanErr::Corrupt);
        }
        let from_node = rank_pos.get(y_pos);
        if from_node == NONE || (from_node as usize) >= node_idx {
            return Err(PackScanErr::Corrupt);
        }
        let src_base = port_off[from_node as usize];
        let src_deg = (port_off[from_node as usize + 1] - src_base) as usize;
        for &code in &ports[e_idx..next_e] {
            let multi = usize::from(code >> 7);
            let sl_byte = usize::from(sl_slice[sl_cur.min(sl_last)]);
            let ns = if multi != 0 { sl_byte } else { 1 };
            sl_cur += multi;
            let seg_start = seg_cur;
            seg_cur += ns;
            if seg_cur > segs.len() {
                return Err(PackScanErr::Corrupt);
            }
            let val = code & PORT_VALUE_MASK;
            if val >= 0x40 {
                return Err(PackScanErr::Corrupt);
            }
            let a = usize::from(val >> 3);
            let b = usize::from(val & 0x07);
            if a >= src_deg || b >= dst_deg {
                return Err(PackScanErr::Corrupt);
            }
            let w_arc = segs[seg_start].eval_f32(d);
            if !is_nonneg_finite(w_arc) {
                return Err(PackScanErr::Corrupt);
            }
            if e_seen & 63 == 63 {
                if let Some(reason) = work.settle(*settled) {
                    return Err(PackScanErr::Stopped(reason));
                }
                *settled += 1;
            }
            e_seen += 1;
            let sp = src_base + a as u32;
            needed_out[sp as usize] = true;
            edges.src_port.push(sp);
            edges.dst_port.push(dst_base + b as u32);
            edges.weight.push(w_arc);
            edges.seg_idx.push(0);
            edges.from_node.push(from_node);
        }
        if sl_cur > sl_len {
            return Err(PackScanErr::Corrupt);
        }
        e_idx = next_e;
    }
    Ok(())
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn pack_hot_down_v3_general(
    rec: &HotClimbFastV3<'_>,
    seg_lens: &[u8],
    x_pos: u32,
    node_idx: usize,
    dst_base: u32,
    dst_deg: usize,
    d: f32,
    eval_mode: EvalMode,
    rank_pos: &RankMap,
    port_off: &[u32],
    needed_out: &mut [bool],
    edges: &mut PackDownEdgesV3,
    work: &mut WorkBatch<'_>,
    settled: &mut usize,
) -> Result<(), PackScanErr> {
    static ONE_SEG_SENTINEL: [u8; 1] = [1];
    let ports = rec.down_ports;
    let segs = rec.down_segs;
    let sl_len = seg_lens.len();
    let sl_slice = if sl_len == 0 { &ONE_SEG_SENTINEL[..] } else { seg_lens };
    let sl_last = sl_slice.len() - 1;
    let mut sl_cur = 0usize;
    let mut seg_cur = 0usize;
    let mut e_idx = 0usize;
    let mut e_seen = 0usize;

    for (&y_pos, &b_len) in rec.up_head_pos.iter().zip(rec.arc_lens) {
        let cnt = usize::from(b_len >> 4);
        if cnt == 0 {
            continue;
        }
        if y_pos >= x_pos {
            return Err(PackScanErr::Corrupt);
        }
        let next_e = e_idx + cnt;
        if next_e > ports.len() {
            return Err(PackScanErr::Corrupt);
        }
        let from_node = rank_pos.get(y_pos);
        if from_node == NONE || (from_node as usize) >= node_idx {
            return Err(PackScanErr::Corrupt);
        }
        let src_base = port_off[from_node as usize];
        let src_deg = (port_off[from_node as usize + 1] - src_base) as usize;
        for &code in &ports[e_idx..next_e] {
            let multi = usize::from(code >> 7);
            let sl_byte = usize::from(sl_slice[sl_cur.min(sl_last)]);
            let ns = if multi != 0 { sl_byte } else { 1 };
            sl_cur += multi;
            let seg_start = seg_cur;
            seg_cur += ns;
            if seg_cur > segs.len() {
                return Err(PackScanErr::Corrupt);
            }
            let val = code & PORT_VALUE_MASK;
            if val >= 0x40 {
                return Err(PackScanErr::Corrupt);
            }
            let a = usize::from(val >> 3);
            let b = usize::from(val & 0x07);
            if a >= src_deg || b >= dst_deg {
                return Err(PackScanErr::Corrupt);
            }
            let (w_arc, seg_rel) = if eval_mode == EvalMode::DMax {
                let rel = ns - 1;
                (segs[seg_start + rel].eval_f32(d), rel)
            } else if ns == 1 {
                (segs[seg_start].eval_f32(d), 0)
            } else {
                eval_entry_multi_outline(&segs[seg_start..seg_cur], d)
            };
            if !is_nonneg_finite(w_arc) {
                return Err(PackScanErr::Corrupt);
            }
            if e_seen & 63 == 63 {
                if let Some(reason) = work.settle(*settled) {
                    return Err(PackScanErr::Stopped(reason));
                }
                *settled += 1;
            }
            e_seen += 1;
            let sp = src_base + a as u32;
            needed_out[sp as usize] = true;
            edges.src_port.push(sp);
            edges.dst_port.push(dst_base + b as u32);
            edges.weight.push(w_arc);
            edges.seg_idx.push(seg_rel as u16);
            edges.from_node.push(from_node);
        }
        if sl_cur > sl_len {
            return Err(PackScanErr::Corrupt);
        }
        e_idx = next_e;
    }
    Ok(())
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn pack_hot_down_v3_slow(
    rec: &HotClimbFastV3<'_>,
    node_idx: usize,
    dst_base: u32,
    dst_deg: usize,
    d: f32,
    eval_mode: EvalMode,
    rank_pos: &RankMap,
    port_off: &[u32],
    needed_out: &mut [bool],
    edges: &mut PackDownEdgesV3,
    work: &mut WorkBatch<'_>,
    settled: &mut usize,
) -> Result<(), PackScanErr> {
    let mut missing_ancestor = false;
    let mut e_seen = 0usize;
    rec.scan_arcs_filtered::<false, false, (u32, u32, usize), PackScanErr>(
        d,
        eval_mode,
        u64::MAX,
        || PackScanErr::Corrupt,
        |y_pos| {
            let from_node = rank_pos.get(y_pos);
            if from_node == NONE || (from_node as usize) >= node_idx {
                missing_ancestor = true;
                return None;
            }
            let src_base = port_off[from_node as usize];
            let src_deg = (port_off[from_node as usize + 1] - src_base) as usize;
            Some((from_node, src_base, src_deg))
        },
        |&mut (from_node, src_base, src_deg), a, b, w_arc, seg_rel, _seg_flat| {
            if a >= src_deg || b >= dst_deg {
                return Err(PackScanErr::Corrupt);
            }
            if e_seen & 63 == 63 {
                if let Some(reason) = work.settle(*settled) {
                    return Err(PackScanErr::Stopped(reason));
                }
                *settled += 1;
            }
            e_seen += 1;
            let sp = src_base + a as u32;
            needed_out[sp as usize] = true;
            edges.src_port.push(sp);
            edges.dst_port.push(dst_base + b as u32);
            edges.weight.push(w_arc);
            edges.seg_idx.push(seg_rel as u16);
            edges.from_node.push(from_node);
            Ok(())
        },
    )?;
    if missing_ancestor {
        return Err(PackScanErr::Corrupt);
    }
    Ok(())
}
