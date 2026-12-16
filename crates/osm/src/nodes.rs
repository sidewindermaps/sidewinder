//! Where the nodes a reader wants are, by id: a bit per node id, a count
//! per 512 bits, and their locations in id order (0 for none yet; a
//! location is stored with its longitude offset by 2^31, so it's never 0).
//!
//! The usual pass: [`Nodes::new`] for the extract's highest node id, then
//! [`Nodes::want`] for each node the ways and relations use (from any
//! thread), [`Nodes::seal`], then [`Nodes::put`] from the node blocks on
//! every core, and [`Nodes::get`]. Memory is a bit per possible id plus 8
//! bytes per wanted node; pages are only taken as they're written.

use anyhow::{Result, ensure};
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Sanity ceiling on node ids accepted by [`Nodes::new`] / [`Nodes::try_new`]:
/// 2^36 (~68.7 billion, over 5x current OpenStreetMap node ids, capping the
/// zero-mapped bitset at 8 GiB virtual memory against malformed PBF inputs).
pub const MAX_NODE_ID: i64 = 1i64 << 36;

/// Maximum valid WGS84 longitude magnitude in 1e-7 degrees (180.0 degrees).
pub const MAX_LON: i32 = 1_800_000_000;
/// Maximum valid WGS84 latitude magnitude in 1e-7 degrees (90.0 degrees).
pub const MAX_LAT: i32 = 900_000_000;

/// Whether `[lon, lat]` (in 1e-7 degrees) lies within valid WGS84 bounds.
#[inline]
pub fn valid_coord(lon: i32, lat: i32) -> bool {
    (-MAX_LON..=MAX_LON).contains(&lon) && (-MAX_LAT..=MAX_LAT).contains(&lat)
}

pub struct Nodes {
    bits: Vec<AtomicU64>,
    rank: Vec<u64>,
    locs: Vec<AtomicU64>,
    any_wanted: AtomicBool,
    sealed: bool,
}

impl std::fmt::Debug for Nodes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Nodes")
            .field("bit_words", &self.bits.len())
            .field("wanted", &self.locs.len())
            .field("sealed", &self.sealed)
            .finish()
    }
}

/// Zeroed atomics, from calloc: pages are only taken as they're written.
fn zeroed_atomics(n: usize) -> Vec<AtomicU64> {
    const {
        assert!(size_of::<u64>() == size_of::<AtomicU64>());
        assert!(align_of::<u64>() == align_of::<AtomicU64>());
    }
    let mut v = std::mem::ManuallyDrop::new(vec![0u64; n]);
    // SAFETY: `AtomicU64` has the exact same size, alignment (checked at compile
    // time above), and bit validity as `u64`. `v` is wrapped in `ManuallyDrop`
    // and we obtain a mutable pointer via `as_mut_ptr()` so write/drop provenance
    // is preserved; ownership of the entire allocation transfers to the new `Vec`.
    unsafe { Vec::from_raw_parts(v.as_mut_ptr().cast::<AtomicU64>(), v.len(), v.capacity()) }
}

fn pack(lon: i32, lat: i32) -> u64 {
    debug_assert!(valid_coord(lon, lat), "out-of-WGS84 coordinate ({lon}, {lat})");
    ((i64::from(lon) + (1i64 << 31)) as u64) << 32 | u64::from(lat as u32)
}

fn unpack(v: u64) -> [i32; 2] {
    [((v >> 32) as i64 - (1i64 << 31)) as i32, v as u32 as i32]
}

impl Nodes {
    /// Allocates a node index covering ids `0..=max_id`, rejecting ids above
    /// [`MAX_NODE_ID`] so malformed inputs cannot trigger unbounded allocation.
    pub fn try_new(max_id: i64) -> Result<Nodes> {
        ensure!(max_id <= MAX_NODE_ID, "max node id {max_id} exceeds limit {MAX_NODE_ID}");
        let words = ((max_id.max(0) as u64 >> 6) + 1) as usize;
        Ok(Nodes {
            bits: zeroed_atomics(words),
            rank: Vec::new(),
            locs: Vec::new(),
            any_wanted: AtomicBool::new(false),
            sealed: false,
        })
    }

    /// Allocates a node index covering ids `0..=max_id`.
    ///
    /// # Panics
    /// Panics if `max_id` exceeds [`MAX_NODE_ID`]. Use [`Nodes::try_new`] to
    /// handle untrusted or out-of-range inputs without panicking.
    pub fn new(max_id: i64) -> Nodes {
        Self::try_new(max_id).expect("max node id exceeds MAX_NODE_ID")
    }

    /// Marks a node as wanted; ids past `new`'s and below 0 are ignored.
    ///
    /// # Panics
    /// Panics if called after [`Nodes::seal`].
    pub fn want(&self, id: i64) {
        assert!(!self.sealed, "Nodes::want called after Nodes::seal");
        if id >= 0 && ((id as usize) >> 6) < self.bits.len() {
            self.bits[id as usize >> 6].fetch_or(1 << (id & 63), Ordering::Relaxed);
            self.any_wanted.store(true, Ordering::Relaxed);
        }
    }

    /// Ends the wanting: counts the wanted nodes and makes room for them.
    ///
    /// # Panics
    /// Panics if called more than once.
    pub fn seal(&mut self) {
        assert!(!self.sealed, "Nodes::seal called more than once");
        let mut rank = Vec::with_capacity(self.bits.len() / 8 + 1);
        let mut n = 0u64;
        for (i, w) in self.bits.iter().enumerate() {
            if i % 8 == 0 {
                rank.push(n);
            }
            n += u64::from(w.load(Ordering::Relaxed).count_ones());
        }
        self.rank = rank;
        self.locs = zeroed_atomics(n as usize);
        self.sealed = true;
    }

    #[inline]
    fn index(&self, id: i64) -> Option<usize> {
        if id < 0 {
            return None;
        }
        let w = id as usize >> 6;
        let word = self.bits.get(w)?.load(Ordering::Relaxed);
        let bit = 1u64 << (id & 63);
        if word & bit == 0 {
            return None;
        }
        let mut r = self.rank[w / 8];
        for b in &self.bits[(w / 8) * 8..w] {
            r += u64::from(b.load(Ordering::Relaxed).count_ones());
        }
        r += u64::from((word & (bit - 1)).count_ones());
        Some(r as usize)
    }

    /// A wanted node's location (1e-7 degrees); others and out-of-WGS84
    /// coordinates are ignored.
    ///
    /// # Panics
    /// Panics if any nodes were wanted and called before [`Nodes::seal`].
    pub fn put(&self, id: i64, lon: i32, lat: i32) {
        if !self.sealed {
            assert!(!self.any_wanted.load(Ordering::Relaxed), "Nodes::put called before Nodes::seal");
            return;
        }
        if !valid_coord(lon, lat) {
            return;
        }
        if let Some(i) = self.index(id) {
            let packed = pack(lon, lat);
            debug_assert_ne!(packed, 0);
            self.locs[i].store(packed, Ordering::Relaxed);
        }
    }

    /// A wanted node's location, once put: [lon, lat] in 1e-7 degrees.
    ///
    /// # Panics
    /// Panics if any nodes were wanted and called before [`Nodes::seal`].
    pub fn get(&self, id: i64) -> Option<[i32; 2]> {
        if !self.sealed {
            assert!(!self.any_wanted.load(Ordering::Relaxed), "Nodes::get called before Nodes::seal");
            return None;
        }
        let v = self.locs[self.index(id)?].load(Ordering::Relaxed);
        (v != 0).then(|| unpack(v))
    }

    /// How many nodes are wanted (0 until sealed).
    pub fn wanted(&self) -> usize {
        self.locs.len()
    }

    /// How many wanted nodes have their location.
    pub fn found(&self) -> usize {
        self.locs.par_iter().filter(|v| v.load(Ordering::Relaxed) != 0).count()
    }

    pub fn heap_bytes(&self) -> usize {
        (self.bits.len() + self.rank.len() + self.locs.len()) * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wanted_nodes_keep_their_places_and_others_have_none() {
        let mut n = Nodes::new(1000);
        for id in [3, 64, 511, 512, 999] {
            n.want(id);
        }
        n.want(-1);
        n.want(5000);
        n.seal();
        n.put(3, -1_800_000_000, 900_000_000);
        n.put(512, 0, 0);
        n.put(999, 123, -456);
        n.put(4, 1, 1);
        assert_eq!(n.get(3), Some([-1_800_000_000, 900_000_000]));
        assert_eq!(n.get(512), Some([0, 0]), "0, 0 is a place, not none");
        assert_eq!(n.get(999), Some([123, -456]));
        assert_eq!(n.get(64), None, "wanted, never put");
        assert_eq!(n.get(4), None, "put, never wanted");
        assert_eq!(n.get(-1), None);
        assert_eq!(n.get(5000), None);
        assert_eq!((n.wanted(), n.found()), (5, 3));
    }

    #[test]
    fn zeroed_atomics_supports_writes_reads_and_drop() {
        let empty = zeroed_atomics(0);
        assert!(empty.is_empty());
        let atomics = zeroed_atomics(2048);
        assert_eq!(atomics.len(), 2048);
        assert!(atomics.iter().all(|a| a.load(Ordering::Relaxed) == 0));
        for (i, a) in atomics.iter().enumerate() {
            a.store((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15), Ordering::Relaxed);
        }
        for (i, a) in atomics.iter().enumerate() {
            assert_eq!(a.load(Ordering::Relaxed), (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        }
    }

    #[test]
    fn try_new_rejects_excessive_max_node_id() {
        assert!(Nodes::try_new(MAX_NODE_ID + 1).is_err());
        assert!(Nodes::try_new(i64::MAX).is_err());
        assert!(Nodes::try_new(0).is_ok());
        assert!(Nodes::try_new(-1).is_ok());
    }

    #[test]
    fn out_of_wgs84_coordinates_are_rejected_and_boundaries_keep() {
        let mut n = Nodes::new(20);
        for id in 0..=8 {
            n.want(id);
        }
        n.seal();

        // Out-of-WGS84 coordinates (including `(i32::MIN, 0)` which would pack to the `0u64` sentinel).
        n.put(0, i32::MIN, 0);
        n.put(1, 1_800_000_001, 0);
        n.put(2, -1_800_000_001, 0);
        n.put(3, 0, 900_000_001);
        n.put(4, 0, -900_000_001);
        assert_eq!(n.found(), 0);
        for id in 0..=4 {
            assert_eq!(n.get(id), None, "node {id} must not store out-of-WGS84 coord");
        }

        // Valid WGS84 boundary coordinates and (0, 0).
        n.put(5, -1_800_000_000, -900_000_000);
        n.put(6, 1_800_000_000, 900_000_000);
        n.put(7, 0, 0);
        // Out-of-bounds put does not overwrite an existing valid coordinate.
        n.put(7, i32::MIN, 0);

        assert_eq!(n.get(5), Some([-1_800_000_000, -900_000_000]));
        assert_eq!(n.get(6), Some([1_800_000_000, 900_000_000]));
        assert_eq!(n.get(7), Some([0, 0]));
        assert_eq!(n.get(8), None);
        assert_eq!(n.found(), 3);
    }

    #[test]
    fn debug_summarizes_nodes_state() {
        let mut n = Nodes::new(100);
        n.want(5);
        assert!(format!("{n:?}").contains("sealed: false"));
        n.seal();
        let dbg = format!("{n:?}");
        assert!(dbg.contains("wanted: 1") && dbg.contains("sealed: true"), "{dbg}");
    }

    #[test]
    #[should_panic(expected = "Nodes::want called after Nodes::seal")]
    fn want_after_seal_panics() {
        let mut n = Nodes::new(10);
        n.seal();
        n.want(1);
    }

    #[test]
    #[should_panic(expected = "Nodes::put called before Nodes::seal")]
    fn put_before_seal_panics() {
        let n = Nodes::new(10);
        n.want(1);
        n.put(1, 0, 0);
    }

    #[test]
    #[should_panic(expected = "Nodes::get called before Nodes::seal")]
    fn get_before_seal_panics() {
        let n = Nodes::new(10);
        n.want(1);
        let _ = n.get(1);
    }

    #[test]
    #[should_panic(expected = "Nodes::seal called more than once")]
    fn double_seal_panics() {
        let mut n = Nodes::new(10);
        n.seal();
        n.seal();
    }

    #[test]
    fn empty_unsealed_put_and_get_are_noops() {
        let n = Nodes::new(10);
        n.put(1, 100, 200);
        assert_eq!(n.get(1), None);
        assert_eq!(n.wanted(), 0);
        assert_eq!(n.found(), 0);
    }
}
