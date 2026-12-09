use super::support::at;
use sidewinder_core::{
    cost::{Metric, Overlay, Params},
    search::{Found, Search},
};
use std::{collections::HashSet, sync::Arc};

fn equal(a: Option<Found>, b: Option<Found>) {
    assert_eq!(a.is_some(), b.is_some());
    if let (Some(a), Some(b)) = (a, b) {
        assert_eq!(a.weight.to_bits(), b.weight.to_bits());
        assert_eq!(a.des, b.des);
        assert_eq!(a.sides, b.sides);
        assert_eq!(a.same_edge, b.same_edge);
        assert_eq!(a.settled, b.settled);
    }
}

#[test]
fn lazy_memo_matches_cached_routes_bits_sides_and_overlays() {
    for seed in 1..=3 {
        let mut g = crate::varied_grid(seed);
        // Exercise known attached and absent sides as well as unknown.
        g.way_sides = Box::leak(
            (0..g.ways.len())
                .map(|i| [0, 1 | (2 << 2), 2 | (1 << 2)][i % 3])
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        let mut search = Search::new(&g);
        for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore"] {
            for overrides in [None, Some(r#"{"hills":"avoid","hills_strength":2.0,"cargo":true,"step_free":true}"#)] {
                let params = Params::builtin(name, overrides).unwrap();
                let lazy = Metric::lazy(&g, params.clone());
                let mut cached = Metric::cached(&g, params);
                // Cached has a tighter measured lower bound today. Equalize
                // only the test's heuristic to isolate storage/memo behavior.
                cached.min_per_m = lazy.min_per_m;
                for penalties in [Vec::new(), (0..g.n_edges() as u32).step_by(3).map(|e| (e, 123.25)).collect()] {
                    let overlay = Arc::new(Overlay::new(penalties));
                    let l = lazy.with_overlay(overlay.clone());
                    let c = cached.with_overlay(overlay);
                    for de in 0..g.n_edges() as u32 * 2 {
                        assert_eq!(l.weight(de).to_bits(), c.weight(de).to_bits());
                        assert_eq!(l.seconds(de).to_bits(), c.seconds(de).to_bits());
                    }
                    let used: HashSet<_> = (0..g.n_edges() as u32).step_by(4).collect();
                    for src in [0, 4, 12, 23] {
                        for dst in 0..g.n_edges() as u32 {
                            let (a, b) = (at(&g, src, 0.2), at(&g, dst, 0.7));
                            equal(search.route(&g, &l, &a, &b), search.route(&g, &c, &a, &b));
                            equal(search.route_penalized(&g, &l, &a, &b, &used), search.route_penalized(&g, &c, &a, &b, &used));
                            equal(
                                search.route_corridor(&g, &l, &a, &b, |de| (de % 5) as f32),
                                search.route_corridor(&g, &c, &a, &b, |de| (de % 5) as f32),
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Kept weights (#274) match working them out, to the bit, for every
/// model, with and without an overlay, the first time and after; and a
/// search under them is the same search.
#[test]
fn kept_weights_match_lazy_ones_to_the_bit() {
    let pool = sidewinder_core::weight_cache::WeightPool::with_pages(3).unwrap();
    for seed in 1..=2 {
        let g = crate::varied_grid(seed);
        let mut search = Search::new(&g);
        for name in ["safer", "direct", "explore", "scofflaw", "walk-chill", "walk-direct", "walk-explore", "car"] {
            for overrides in [None, Some(r#"{"hills":"avoid","hills_strength":2.0,"step_free":true}"#)] {
                let params = Params::builtin(name, overrides).unwrap();
                let lazy = Metric::lazy(&g, params.clone());
                let kept = Metric::lazy(&g, params).with_weight_pool(&pool);
                assert!(kept.is_paged() && !kept.is_cached());
                for penalties in [Vec::new(), (0..g.n_edges() as u32).step_by(3).map(|e| (e, 123.25)).collect()] {
                    let overlay = Arc::new(Overlay::new(penalties));
                    let (l, k) = (lazy.with_overlay(overlay.clone()), kept.with_overlay(overlay));
                    for _ in 0..2 {
                        for de in 0..g.n_edges() as u32 * 2 {
                            assert_eq!(l.weight(de).to_bits(), k.weight(de).to_bits());
                            assert_eq!(l.seconds(de).to_bits(), k.seconds(de).to_bits());
                            let ((lw, ls), (kw, ks)) = (l.weight_and_seconds(de), k.weight_and_seconds(de));
                            assert_eq!((lw.to_bits(), ls.to_bits()), (kw.to_bits(), ks.to_bits()));
                        }
                    }
                    for src in [0, 7, 23] {
                        for dst in (0..g.n_edges() as u32).step_by(5) {
                            let (a, b) = (at(&g, src, 0.2), at(&g, dst, 0.7));
                            equal(search.route(&g, &l, &a, &b), search.route(&g, &k, &a, &b));
                        }
                    }
                }
            }
        }
    }
}

/// A restricted metric keeps its own weights, not the pool's.
#[test]
fn restricting_a_kept_metric_caches_it() {
    let g = crate::varied_grid(1);
    let pool = sidewinder_core::weight_cache::WeightPool::with_pages(1).unwrap();
    let mut m = Metric::lazy(&g, Params::builtin("safer", None).unwrap()).with_weight_pool(&pool);
    m.restrict(|e| e % 2 == 0);
    assert!(m.is_cached() && !m.is_paged());
    assert!(!m.usable(2) && !m.usable(3));
}
