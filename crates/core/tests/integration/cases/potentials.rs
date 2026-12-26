//! Hierarchy potential estimates as served: a pool of profiles written to disk
//! and read back (`hierarchy::Pool`), each request's model
//! bounded by its own profile or another's divided by λ (`cost::lowering`),
//! against the Bellman-Ford oracle, with private streets opened at a leg's
//! ends, an overlay, and the detour cap's retries.
use super::support::{at, close, reference, unsided, validate};
use super::{Random, varied_grid};
use sidewinder_core::cost::{self, Metric, Overlay, Params};
use sidewinder_core::graph::Graph;
use sidewinder_core::hierarchy::{self, Junctions, OrderParams, Pool, customize, weights};
use sidewinder_core::preferences;
use sidewinder_core::rider_ends::{RIDER_BIKE, RIDER_FOOT, View};
use sidewinder_core::search::{Search, Snap, potential::Query};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The pool the tests serve: the design's five without the car, and Local
/// walks, so a walk's settings have a profile of their own rules.
const POOL: [&str; 5] = ["safer", "direct", "explore", "walk-direct", "walk-chill"];

/// The pool with Safer at its detour cap's 1600 rung.
const POOL_RUNG: [&str; 6] = ["safer", "direct", "explore", "walk-direct", "walk-chill", "safer-at-1600"];

/// Writes `g`'s hierarchy and each profile's weights into `dir`, as
/// `sidewinder hierarchy --customize` does; returns the `.hier`.
pub(super) fn write_pool(g: &Graph, dir: &Path, names: &[&str]) -> PathBuf {
    let entries: Vec<(&str, Params)> = names
        .iter()
        .map(|&name| {
            // `safer-at-1600` is Safer at a retry's distance influence,
            // as the command has it.
            let p = if let Some((base, influence)) = name.split_once("-at-") {
                Params {
                    distance_influence: influence.parse().unwrap(),
                    ..Params::builtin(base, None).unwrap()
                }
            } else {
                Params::builtin(name, None).unwrap()
            };
            (name, p)
        })
        .collect();
    let refs: Vec<(&str, &Params)> = entries.iter().map(|(n, p)| (*n, p)).collect();
    write_pool_params(g, dir, &refs)
}

/// Writes `g`'s hierarchy and arbitrary `(label, Params)` weights into `dir`.
pub(super) fn write_pool_params(g: &Graph, dir: &Path, entries: &[(&str, &Params)]) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let j = Junctions::of(g);
    let order = hierarchy::junction_order(
        &j,
        &OrderParams {
            leaf: 4,
            ..OrderParams::default()
        },
    );
    let h = hierarchy::junction_hierarchy(&j, &order).unwrap();
    let hier = dir.join("g.swmap.hier");
    h.write(&hier, &serde_json::json!({"graph": hierarchy::stamp_of(g)})).unwrap();
    let (down, id) = (h.down(), h.id());
    for &(name, p) in entries {
        let profile = weights::Profile::of(g, name, p);
        let c = weights::customize(g, &h, &down, &profile);
        weights::write(&weights::path_for(&hier, &profile), g, &id, &profile, &c, &serde_json::json!({})).unwrap();
    }
    hier
}

fn scratch(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("sidewinder-pool-{label}-{}", std::process::id()))
}

/// The requests: every profile by bike and on foot with the rider's settings,
/// custom profiles' knobs at their ends, a retry's higher distance influence,
/// turn prices lowered (λ over turns), Alleycat (no profile bounds it), and
/// a negative turn price (never a potential). Each with whether the pool
/// bounds it.
fn requests() -> Vec<(String, Params, bool)> {
    let mut out = Vec::new();
    for mode in ["bike", "foot"] {
        for profile in ["calm", "direct", "explore"] {
            for (hills, settings) in [("any", false), ("avoid", false), ("seek", false), ("any", true), ("avoid", true)] {
                let p = Params::for_request(mode, profile, settings, settings, hills, settings, settings).unwrap();
                // Explore walks (walk-explore) have no profile in the pool.
                let bounded = !(mode == "foot" && profile == "explore");
                out.push((format!("{mode} {profile} hills {hills} settings {settings}"), unsided(p), bounded));
            }
        }
    }
    let tuned = |base: &str, knobs: &str| preferences::on(&Params::builtin(base, None).unwrap(), base, knobs).unwrap();
    for (base, knobs) in [
        ("safer", r#"{"crossings": 2}"#),
        ("safer", r#"{"busy": 2, "detour": 2, "turns": 0.2}"#),
        ("safer", r#"{"parks": 2, "vibrant": 2, "busy": 0.333, "detour": 0.5}"#),
        ("safer", r#"{"primary": 0.2, "residential": 5, "fastRoads": 0.2, "cycleways": 2}"#),
        ("explore", r#"{"parks": 2, "vibrant": 2, "crossings": 2}"#),
        ("direct", r#"{"detour": 2, "service": 5}"#),
        ("walk-direct", r#"{"busy": 2, "crossings": 2, "detour": 2}"#),
        ("walk-chill", r#"{"parks": 2, "vibrant": 0.5}"#),
        ("walk-blank", r#"{"paths": 5, "sidewalks": 5, "primary": 0.2}"#),
    ] {
        out.push((format!("{base} tuned {knobs}"), unsided(tuned(base, knobs)), true));
    }
    let calm = Params::builtin("safer", None).unwrap();
    for rung in [400.0, 800.0, 1600.0, 3200.0] {
        out.push((
            format!("calm retry at {rung}"),
            Params {
                distance_influence: rung,
                detour_cap: 0.0,
                ..calm.clone()
            },
            true,
        ));
    }
    out.push((
        "calm with cheaper turns".into(),
        Params {
            left: 4.0,
            right: 8.0,
            cross_busy: 20.0,
            ..calm.clone()
        },
        true,
    ));
    out.push(("scofflaw".into(), Params::builtin("scofflaw", None).unwrap(), false));
    out.push(("calm with a negative turn".into(), Params { left: -1.0, ..calm }, false));
    out
}

/// A request's model with a leg's view of private streets and an overlay.
fn shaped<'g>(m: &Metric<'g>, view: &Option<View>, overlay: Option<&Arc<Overlay>>) -> Metric<'g> {
    let m = match view {
        Some(v) => m.with_rider_view(v.clone()),
        None => m.clone(),
    };
    match overlay {
        Some(o) => m.with_overlay(o.clone()),
        None => m,
    }
}

/// Where a finish is reached from, as the search seeds the potential.
fn seeds(g: &Graph, m: &Metric, dst: &Snap) -> [(u32, f32); 2] {
    let et = dst.edge;
    let part = |de: u32, share: f64| {
        if m.usable(de) {
            (f64::from(m.weight(de)) * share) as f32
        } else {
            f32::INFINITY
        }
    };
    [
        (g.edge_from(et as usize), part(et * 2, dst.frac)),
        (g.edge_to(et as usize), part(et * 2 + 1, 1.0 - dst.frac)),
    ]
}

/// Exact minimum remaining cost to `dst` after arriving at `head(de)` along
/// each directed edge `de` (turns included), via Bellman-Ford on the reversed
/// turn-expanded graph.
fn remaining_from_each_dir(g: &Graph, m: &Metric, dst: &Snap) -> Vec<f64> {
    let n = g.n_edges() * 2;
    let mut rem = vec![f64::INFINITY; n];
    let mut arcs = Vec::new();
    for de in 0..n as u32 {
        if !m.usable(de) {
            continue;
        }
        for &next in g.out_arcs(g.head(de)) {
            let turn = f64::from(m.turn(de, next));
            let cost = f64::from(m.weight(next));
            if !turn.is_finite() || !cost.is_finite() {
                continue;
            }
            if next / 2 == dst.edge {
                let share = if next % 2 == 0 { dst.frac } else { 1.0 - dst.frac };
                rem[de as usize] = rem[de as usize].min(turn + cost * share);
            }
            arcs.push((de as usize, next as usize, turn + cost));
        }
    }
    for _ in 0..n {
        let mut changed = false;
        for &(a, b, w) in &arcs {
            let cand = w + rem[b];
            if cand < rem[a] {
                rem[a] = cand;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    rem
}

/// Tests 2 and 3 of section 6: for every request the pool bounds, the
/// estimate never overestimates the way on from any junction (2), and the
/// search with it finds the oracle's best for every pair (3), on today's
/// network and with private streets opened at the leg's ends, with and
/// without an overlay. Every model is searched without its long-leg gate,
/// with weighted A* asked for: the potential turns it off.
#[test]
fn the_pools_estimate_keeps_the_best_route_for_every_request() {
    for seed in 1..=6u32 {
        let mut g = varied_grid(seed);
        // Two private streets in one area on even seeds: the pool is
        // customized with them open.
        let private = seed % 2 == 0;
        if private {
            super::private_streets::private(&mut g, &[3, 9], &[[3, 1], [9, 1]], RIDER_BIKE | RIDER_FOOT);
        }
        let dir = scratch(&format!("reference-{seed}"));
        // Safer's 1600 rung on four seeds of six.
        let rung = seed % 3 != 0;
        let names: &[&str] = if rung { &POOL_RUNG } else { &POOL };
        let pool = Pool::load(&write_pool(&g, &dir, names), &g).unwrap();
        assert!(pool.refused.is_empty(), "{:?}", pool.refused);
        assert_eq!(pool.profiles.len(), names.len());
        let mut listed = pool.names();
        listed.sort_unstable();
        let mut want = POOL.to_vec();
        want.sort_unstable();
        assert_eq!(listed, want, "health lists no rung");
        assert_eq!(pool.all_names().len(), names.len());
        assert_eq!(pool.rider_ends(), Some(sidewinder_core::rider_ends::RULES));
        let mut rng = Random(seed * 2027);
        let queries: Vec<_> = (0..24)
            .map(|_| {
                (
                    at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0),
                    at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0),
                )
            })
            .collect();
        let overlay = Arc::new(Overlay::new((0..g.n_edges() as u32).step_by(3).map(|e| (e, 40.0 + e as f32)).collect()));
        let mut search = Search::new(&g);
        let mut query = Query::default();
        let mut blend = Query::default();
        let mut blended = 0;
        for (name, p, bounded) in requests() {
            let p = Params {
                long_leg_m: 0.0,
                long_leg_weight: 1.5,
                tile_leg_weight: 1.5,
                ..p
            };
            let potential = pool.potential_for(&g, &p);
            assert_eq!(potential.is_some(), bounded, "seed {seed}, {name}");
            if let Some(e) = &potential {
                assert!(
                    e.divide >= 1.0 && e.divide.is_finite() && e.per_m >= 0.0,
                    "{name}: divided by {}, {} a metre",
                    e.divide,
                    e.per_m
                );
                // A retry under the rung is a per-arc Mix2 blend of Safer's and
                // the rung's; at it, the rung's own; over it, the rung's plus
                // the rest of its influence a metre. Nothing else blends.
                let share = e.blend_share();
                match name.strip_prefix("calm retry at ").map(|r| r.parse::<f32>().unwrap()) {
                    _ if !rung => assert!(share.is_none(), "seed {seed}, {name}"),
                    Some(1600.0) => assert!(share.is_none() && e.per_m == 0.0 && e.divide == 1.0, "seed {seed}, {name}"),
                    Some(r) if r < 1600.0 => {
                        let c = (r - 200.0) / 1400.0;
                        assert!(e.potentials.is_mix2() && e.blend.is_none(), "seed {seed}, {name}: expected Mix2");
                        assert!(
                            share.is_some_and(|b| (b - c).abs() < 1e-3) && e.per_m == 0.0 && e.divide == 1.0,
                            "seed {seed}, {name}: {share:?}"
                        );
                        let [c0, c1] = e.potentials.mix2_coeffs().unwrap();
                        assert!((c0 + c1 - 1.0).abs() < 1e-3, "seed {seed}, {name}: the parts add up to one ({c0} + {c1})");
                        assert_eq!(e.looseness(), 1.0);
                    }
                    Some(_) => assert!(share.is_none() && e.divide == 1.0 && (e.per_m - 1.6).abs() < 1e-3, "seed {seed}, {name}"),
                    None => assert!(share.is_none(), "seed {seed}, {name}"),
                }
                blended += usize::from(share.is_some());
            }
            let base = Metric::cached(&g, p.clone());
            let with = base.clone().with_potential(potential.clone());
            assert_eq!(with.potential.is_some(), bounded, "{name}");
            for (k, (src, dst)) in queries.iter().enumerate() {
                let views: Vec<Option<View>> = if private {
                    vec![None, View::for_leg(&base, src.edge, dst.edge)]
                } else {
                    vec![None]
                };
                for view in views {
                    for overlaid in [false, true] {
                        let overlay = overlaid.then_some(&overlay);
                        let (plain, m) = (shaped(&base, &view, overlay), shaped(&with, &view, overlay));
                        let g = &g;
                        let context = format!(
                            "seed {seed}, {name}, view {}, overlay {overlaid}, {}:{} -> {}:{}",
                            view.is_some(),
                            src.edge,
                            src.frac,
                            dst.edge,
                            dst.frac
                        );
                        let expected = reference(g, &plain, src, dst);
                        let found = search.route(g, &m, src, dst);
                        assert_eq!(found.is_some(), expected.is_some(), "{context}");
                        if let (Some(found), Some(expected)) = (found, expected) {
                            close(f64::from(found.weight), expected, &context);
                            validate(g, &m, src, dst, &found);
                        }
                        // Test 2: after arriving at any junction along any usable
                        // direction `de`, the estimate at `head(de)` never
                        // exceeds the exact remaining cost from `de` to `dst`
                        // (including split-turn `a + b` residuals, where `a(de)`
                        // and `b(target)` are dropped).
                        if let Some(est) = &m.potential
                            && !overlaid
                            && k < 4
                        {
                            let seeds = seeds(g, &m, dst);
                            query.prepare(&est.potentials, &seeds);
                            if let Some((b, _)) = &est.blend {
                                blend.prepare(b, &seeds);
                            }
                            let last = f64::from(g.edge_len(dst.edge as usize));
                            let rem = remaining_from_each_dir(g, &plain, dst);
                            for (de, &best) in rem.iter().enumerate() {
                                if !best.is_finite() {
                                    continue;
                                }
                                let v = g.head(de as u32);
                                let metres = (sidewinder_core::graph::haversine(g.coord(v), dst.point) - last).max(0.0);
                                let mut estimate = f64::from(query.get(&est.potentials, v) / est.divide) + f64::from(est.per_m) * metres;
                                if let Some((b, share)) = &est.blend {
                                    estimate += f64::from(share * blend.get(b, v));
                                }
                                assert!(
                                    estimate <= best * (1.0 + 1e-5) + 1e-3,
                                    "{context}: dir {de} -> junction {v} estimated {estimate}, best remaining {best}"
                                );
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(blended, if rung { 2 } else { 0 }, "seed {seed}: the retries at 400 and 800 blend");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Test 3's detour-cap retries: a capped leg searched with the pool's
/// estimate (each retry keeps the leg's own, Direct's reference gets
/// Direct's, as the server gives them) finds the same routes as without
/// any estimate, retry after retry. The cap is tightened so most legs retry.
#[test]
fn the_detour_caps_retries_keep_the_pools_estimate_and_the_best_route() {
    use sidewinder_core::plan;
    for seed in 1..=6u32 {
        let g = varied_grid(seed);
        let dir = scratch(&format!("capped-{seed}"));
        // With Safer's 1600 rung on odd seeds: a Safer retry's
        // estimate blends Safer's and the rung's potentials.
        let rung = seed % 2 == 1;
        let pool = Arc::new(Pool::load(&write_pool(&g, &dir, if rung { &POOL_RUNG[..] } else { &POOL[..] }), &g).unwrap());
        let mut rng = Random(seed * 77);
        let (mut retried, mut searched) = (0, 0);
        for (profile, settings) in [("safer", false), ("calm", true), ("walk-chill", false)] {
            let p = Params {
                detour_cap: 1.05,
                detour_extra_m: 0.0,
                hills: if settings { "avoid".into() } else { "any".into() },
                ..unsided(Params::builtin(profile, None).unwrap())
            };
            let base = Metric::cached(&g, p.clone());
            let with = base.clone().with_potential(pool.potential_for(&g, &p));
            assert!(with.potential.is_some(), "{profile}");
            for _ in 0..32 {
                let src = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                let dst = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                let mut plain_search = Search::new(&g);
                let expected = plan::capped(&mut plain_search, &g, &base, &src, &dst, |q| {
                    Box::new(Metric::lazy(&g, q).with_overlay_from(&base))
                });
                let mut search = Search::new(&g);
                let mut potentials = 0;
                let found = plan::capped(&mut search, &g, &with, &src, &dst, |q| {
                    let potential = pool.potential_for(&g, &q);
                    potentials += usize::from(potential.is_some());
                    Box::new(Metric::lazy(&g, q).with_potential(potential).with_overlay_from(&with))
                });
                searched += 1;
                retried += usize::from(potentials > 0);
                let context = format!(
                    "seed {seed}, {profile} settings {settings}, {}:{} -> {}:{}",
                    src.edge, src.frac, dst.edge, dst.frac
                );
                assert_eq!(found.is_some(), expected.is_some(), "{context}");
                if let (Some((found, fm)), Some((expected, em))) = (found, expected) {
                    // Each retry had an estimate, and found what the plain one did.
                    assert_eq!(fm.is_some(), em.is_some(), "{context}: the same retries");
                    if let Some(fm) = &fm {
                        assert!(fm.potential.is_some(), "{context}: a retry without the estimate");
                        // With the rung, a Safer retry's estimate is a blend
                        // under it, its own at it, and the rung's plus the
                        // rest a metre over it; nothing else blends.
                        let e = fm.potential.as_ref().unwrap();
                        let d = fm.p.distance_influence;
                        if rung && profile == "safer" {
                            let expected = if d < 1600.0 {
                                e.potentials.is_mix2() && e.blend.is_none() && e.divide == 1.0
                            } else {
                                !e.is_blended() && e.divide == 1.0 && (e.per_m - (d - 1600.0) / 1000.0).abs() < 1e-3
                            };
                            assert!(expected, "{context}: the retry at {d}'s estimate");
                        } else {
                            assert!(!e.is_blended(), "{context}: a blend");
                        }
                    }
                    // The same cost, not only the same length.
                    close(f64::from(found.weight), f64::from(expected.weight), &context);
                    close(found.distance, expected.distance, &context);
                }
            }
        }
        assert!(retried > 0, "seed {seed}: no leg retried out of {searched}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Test 4 of section 6, and the 1b review's fourth finding: λ
/// (`cost::lowering`) bounds every direction's weight with its least turn
/// folded in, and every turn and crossing, of every request against the
/// profile that bounds it, on the opened network, including the rider's
/// settings and turn prices lowered by a custom profile or by hand. Checked
/// with λ, not by customizing on the settings.
#[test]
fn lambda_bounds_every_weight_and_turn_of_every_request() {
    let (mut checked, mut bounded_more) = (0, 0);
    for seed in 1..=8u32 {
        let mut g = varied_grid(seed);
        if seed % 2 == 0 {
            super::private_streets::private(&mut g, &[3, 9], &[[3, 1], [9, 1]], RIDER_BIKE | RIDER_FOOT);
        }
        for name in POOL {
            let s = weights::Profile::of(&g, name, &Params::builtin(name, None).unwrap());
            let ms = s.metric(&g);
            let ws_base = customize::direction_weights(&ms, false);
            let ws = customize::direction_weights(&ms, s.least_turn);
            for (label, t, _) in requests() {
                let Some(lambda) = cost::lowering(&s.params, &t, s.least_turn) else {
                    continue;
                };
                // The estimate's form (`cost::bound`): divided by Λ, plus a
                // weight a metre; never a weaker divisor than λ's alone.
                let (divide, per_m) = cost::bound(&s.params, &t, s.least_turn).unwrap();
                assert!(divide <= lambda && per_m >= 0.0 && (per_m > 0.0 || divide == lambda), "{name} for {label}");
                bounded_more += usize::from(per_m > 0.0);
                let mt = Metric::lazy(&g, unsided(t.clone())).with_rider_view(View::everywhere());
                let wt_base = customize::direction_weights(&mt, false);
                for de in 0..g.n_edges() * 2 {
                    // Soundness invariant for split-turn `a + b` filtering:
                    // `w_s[de] == INF => w_t[de] == INF`.
                    if !ws_base[de].is_finite() {
                        assert!(
                            !wt_base[de].is_finite(),
                            "seed {seed}, {name} for {label}: direction {de} finite in target ({}) but INF in source",
                            wt_base[de]
                        );
                        continue;
                    }
                    assert!(
                        wt_base[de] * lambda >= ws_base[de] * (1.0 - 1e-5),
                        "seed {seed}, {name} for {label}: direction {de} {} under λ {lambda} against {}",
                        wt_base[de],
                        ws_base[de]
                    );
                    let len = g.edge_len(de / 2);
                    assert!(
                        wt_base[de] >= (ws_base[de] / divide + per_m * len) * (1.0 - 1e-5),
                        "seed {seed}, {name} for {label}: direction {de} {} under {} / {divide} + {per_m} x {len}",
                        wt_base[de],
                        ws_base[de]
                    );
                    if ws[de].is_finite() {
                        assert!(ws[de] >= ws_base[de] * (1.0 - 1e-6), "seed {seed}, {name}: folded weight fell below base");
                    }
                }
                if s.least_turn {
                    for de in 0..g.n_edges() as u32 * 2 {
                        for &next in g.out_arcs(g.head(de)) {
                            let (a, b) = (ms.turn(de, next), mt.turn(de, next));
                            if !a.is_finite() {
                                assert!(
                                    !b.is_finite(),
                                    "seed {seed}, {name} for {label}: turn {de}->{next} finite in target ({b}) but INF in source"
                                );
                                continue;
                            }
                            assert!(
                                b * lambda >= a * (1.0 - 1e-5),
                                "seed {seed}, {name} for {label}: turn {de}->{next} {b} under λ {lambda} against {a}"
                            );
                            assert!(
                                b * divide >= a * (1.0 - 1e-5),
                                "seed {seed}, {name} for {label}: turn {de}->{next} {b} under divide {divide} against {a}"
                            );
                        }
                    }
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 100 && bounded_more > 20, "{checked} checked, {bounded_more} with a weight a metre");
    // Lowered turn prices raise λ where least turns are folded in, and
    // only there; a rider's settings price no turn.
    let calm = Params::builtin("safer", None).unwrap();
    let cheaper = Params { left: 8.0, ..calm.clone() };
    assert_eq!(cost::lowering(&calm, &cheaper, false), Some(1.0));
    assert!((cost::lowering(&calm, &cheaper, true).unwrap() - 2.0).abs() < 1e-6);
    let seek = Params::for_request("bike", "calm", false, false, "seek", false, false).unwrap();
    assert_eq!(cost::lowering(&calm, &seek, true), Some(cost::modifier_factor_max(&seek)));
    // A setting the profile has and the request doesn't: no λ from it.
    assert_eq!(cost::lowering(&seek, &calm, true), None);
    // The car's styles only raise its weights and turn preferences.
    let car = Params::builtin("car", None).unwrap();
    for style in ["car-no-highways", "car-fewer-turns"] {
        for with_turns in [false, true] {
            assert_eq!(
                cost::lowering(&car, &Params::builtin(style, None).unwrap(), with_turns),
                Some(1.0),
                "{style} with_turns={with_turns}"
            );
        }
    }
    assert_eq!(cost::lowering(&Params::builtin("car-no-highways", None).unwrap(), &car, false), None);
    assert_eq!(cost::lowering(&Params::builtin("car-no-highways", None).unwrap(), &car, true), None);
    // Another mode or rules: none.
    assert_eq!(cost::lowering(&calm, &Params::builtin("direct", None).unwrap(), true), None);
    assert_eq!(cost::lowering(&calm, &Params::builtin("scofflaw", None).unwrap(), true), None);
}

#[test]
fn a_loose_divisor_still_uses_the_potential() {
    // Hills sought divide Safer's weights by 24.6; cargo divides by 4.2.
    // Both use the hierarchy potential rather than falling back to straight line.
    let g = varied_grid(3);
    let dir = scratch("loose");
    let pool = Pool::load(&write_pool(&g, &dir, &["safer"]), &g).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    for (settings, loose) in [(r#"{"hills": "seek"}"#, true), (r#"{"cargo": true}"#, false)] {
        let p = Params::builtin("safer", Some(settings)).unwrap();
        let e = pool.potential_for(&g, &p).unwrap();
        assert_eq!(e.divide > 8.0, loose, "{settings}: divided by {}", e.divide);
        let m = Metric::cached(&g, p).with_potential(Some(e));
        assert!(m.potential.is_some(), "{settings}: potential is always used");
    }
}

/// The blend's identity: every direction's weight, with its least
/// turn folded in as customized, under a Safer retry at 400 or 800 is
/// `1 - c` times Safer's plus `c` times Safer's at 1600, on the opened
/// network, with private streets; and the same directions are usable.
#[test]
fn a_retry_between_two_rungs_weighs_their_blend() {
    for seed in [2u32, 5] {
        let mut g = varied_grid(seed);
        if seed % 2 == 0 {
            super::private_streets::private(&mut g, &[3, 9], &[[3, 1], [9, 1]], RIDER_BIKE | RIDER_FOOT);
        }
        let calm = Params::builtin("safer", None).unwrap();
        let at = |d: f32| {
            let p = Params {
                distance_influence: d,
                detour_cap: 0.0,
                ..calm.clone()
            };
            let s = weights::Profile::of(&g, "", &p);
            assert!(s.least_turn);
            customize::direction_weights(&s.metric(&g), s.least_turn)
        };
        let (lower, upper) = (at(200.0), at(1600.0));
        for d in [400.0f32, 800.0] {
            let c = (d - 200.0) / 1400.0;
            let t = at(d);
            for de in 0..t.len() {
                assert_eq!(t[de].is_finite(), lower[de].is_finite(), "seed {seed}, {d}: direction {de}");
                assert_eq!(t[de].is_finite(), upper[de].is_finite(), "seed {seed}, {d}: direction {de}");
                if t[de].is_finite() {
                    let blend = f64::from(1.0 - c) * f64::from(lower[de]) + f64::from(c) * f64::from(upper[de]);
                    assert!(
                        (blend - f64::from(t[de])).abs() <= 1e-5 * f64::from(t[de]) + 1e-4,
                        "seed {seed}, {d}: direction {de} {} against {blend}",
                        t[de]
                    );
                }
            }
        }
    }
}

/// Two rungs: with Safer at 1600 and at 6400 in the pool, each retry
/// takes the nearest pair (3200 blends the two rungs), the top rung's own
/// or the rung plus the rest a metre over it; Safer with a rider's
/// settings takes a rung's potential divided as before. Every one finds the
/// oracle's best and never estimates more than the best way on.
#[test]
fn every_rung_and_setting_keeps_the_best_route() {
    for seed in 1..=3u32 {
        let g = varied_grid(seed);
        let dir = scratch(&format!("rungs-{seed}"));
        let pool = Pool::load(&write_pool(&g, &dir, &["safer", "safer-at-1600", "safer-at-6400"]), &g).unwrap();
        assert!(pool.refused.is_empty(), "{:?}", pool.refused);
        let calm = Params::builtin("safer", None).unwrap();
        let retry = |d: f32| Params {
            distance_influence: d,
            detour_cap: 0.0,
            ..calm.clone()
        };
        let mut requests: Vec<(String, Params)> = [400.0, 800.0, 1600.0, 3200.0, 6400.0, 12800.0]
            .into_iter()
            .map(|d| (format!("retry at {d}"), retry(d)))
            .collect();
        for settings in [r#"{"cargo": true}"#, r#"{"hills": "avoid"}"#, r#"{"new_rider": true}"#] {
            let p = Params::builtin("safer", Some(settings)).unwrap();
            let retried = Params {
                distance_influence: 3200.0,
                detour_cap: 0.0,
                ..p.clone()
            };
            requests.push((format!("{settings} retried at 3200"), retried));
            requests.push((settings.to_string(), p));
        }
        let mut rng = Random(seed * 31);
        let mut search = Search::new(&g);
        let (mut query, mut blend) = (Query::default(), Query::default());
        for (name, p) in requests {
            let e = pool.potential_for(&g, &p).unwrap();
            let d = p.distance_influence;
            let share = e.blend_share();
            if name.starts_with("retry") {
                let expected = match d {
                    400.0 | 800.0 => e.potentials.is_mix2() && share.is_some_and(|c| (c - (d - 200.0) / 1400.0).abs() < 1e-3),
                    3200.0 => e.potentials.is_mix2() && share.is_some_and(|c| (c - 1.0 / 3.0).abs() < 1e-3),
                    1600.0 | 6400.0 => share.is_none() && e.divide == 1.0 && e.per_m == 0.0,
                    _ => share.is_none() && e.divide == 1.0 && (e.per_m - 6.4).abs() < 1e-3,
                };
                assert!(expected, "seed {seed}, {name}: {share:?}, / {}, + {}", e.divide, e.per_m);
            } else {
                // A setting: never a blend. At Safer's own influence Safer's
                // potential divided (a rung's divisor is larger there); a
                // retry's, among equal divisors, the least a metre: a rung.
                let (which, _, _) = pool.which(&g, &p).unwrap();
                let rung = which.starts_with("safer-at-");
                assert!(
                    share.is_none() && rung == (d > 200.0) && (rung || which == "safer"),
                    "seed {seed}, {name}: {which}"
                );
            }
            let plain = Metric::cached(&g, p.clone());
            let m = plain.clone().with_potential(Some(e.clone()));
            assert!(m.potential.is_some(), "seed {seed}, {name}");
            for k in 0..16 {
                let src = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                let dst = at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0);
                let context = format!("seed {seed}, {name}, {}:{} -> {}:{}", src.edge, src.frac, dst.edge, dst.frac);
                let expected = reference(&g, &plain, &src, &dst);
                let found = search.route(&g, &m, &src, &dst);
                assert_eq!(found.is_some(), expected.is_some(), "{context}");
                if let (Some(found), Some(expected)) = (found, expected) {
                    close(f64::from(found.weight), expected, &context);
                }
                if k < 3 {
                    let seeds = seeds(&g, &m, &dst);
                    query.prepare(&e.potentials, &seeds);
                    if let Some((b, _)) = &e.blend {
                        blend.prepare(b, &seeds);
                    }
                    let last = f64::from(g.edge_len(dst.edge as usize));
                    let rem = remaining_from_each_dir(&g, &plain, &dst);
                    for (de, &best) in rem.iter().enumerate() {
                        if !best.is_finite() {
                            continue;
                        }
                        let v = g.head(de as u32);
                        let metres = (sidewinder_core::graph::haversine(g.coord(v), dst.point) - last).max(0.0);
                        let mut estimate = f64::from(query.get(&e.potentials, v) / e.divide) + f64::from(e.per_m) * metres;
                        if let Some((b, share)) = &e.blend {
                            estimate += f64::from(share * blend.get(b, v));
                        }
                        assert!(
                            estimate <= best * (1.0 + 1e-5) + 1e-3,
                            "{context}: dir {de} -> junction {v} estimated {estimate}, best remaining {best}"
                        );
                    }
                }
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
