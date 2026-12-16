//! Disjoint-set union (union-find) helpers over `Big<u32>`.

use crate::mapped_arrays::Big;

/// Allocates an identity parent array `[0, 1, ..., n - 1]`.
pub(crate) fn fresh(n: usize) -> Big<u32> {
    let mut parent: Big<u32> = Big::zeroed(n);
    for (i, p) in parent.iter_mut().enumerate() {
        *p = i as u32;
    }
    parent
}

/// Finds the representative of `n` with path halving.
pub(crate) fn root(parent: &mut [u32], mut n: u32) -> u32 {
    while parent[n as usize] != n {
        parent[n as usize] = parent[parent[n as usize] as usize];
        n = parent[n as usize];
    }
    n
}

/// Unions the sets containing `a` and `b`, attaching the larger root to the smaller.
pub(crate) fn join(parent: &mut [u32], a: u32, b: u32) {
    let (a, b) = (root(parent, a), root(parent, b));
    parent[a.max(b) as usize] = a.min(b);
}
