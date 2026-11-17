//! Writing a graph file a section at a time, as the build finishes each, so
//! the whole graph never has to be in memory: the US graph is about 15 GB.
//! The bytes are `graph::save`'s, and the fixture test holds the two to that.

use anyhow::{Context, Result, bail};
use bytemuck::Pod;
use sidewinder_core::graph::{self, FORMAT, Graph};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// What `graph::save` starts a file with.
const MAGIC: &[u8; 8] = b"BYWAYG03";
const _: () = assert!(FORMAT == 3, "a new graph format: check MAGIC and this layout against graph::save");

pub struct GraphFile {
    file: File,
    /// The sections in the file's order (core's), each with its length in
    /// bytes once that's known.
    sections: Vec<(&'static str, Option<u64>)>,
}

fn align(x: u64) -> u64 {
    (x + 63) & !63
}

impl GraphFile {
    pub fn create(path: &Path) -> Result<GraphFile> {
        // Core says which sections there are, and in what order.
        let none = Graph {
            car_roads: false,
            car_ways: &[],
            car_signs: &[],
            car_exits: &[],
            car_exit_index: Box::leak(Box::new(std::sync::OnceLock::new())),
            car_turn_bans: &[],
            car_via_states: &[],
            car_via_turns: &[],
            car_via_back: &[],
            car_via_clones: &[],
            car_ends: &[],
            car_islands: &[],
            rider_ways: &[],
            bike_ends: &[],
            foot_ends: &[],
            rider_end_bits: &[],
            rider_islands: &[],
            rider_area_bits: Box::leak(Box::new(std::sync::OnceLock::new())),
            rider_ends: false,

            coverage: &[],
            coverage_bbox: &[],
            area: &[],
            cross_streets: &[],
            cross_bridges: &[],
            cross_lights: &[],
            cross_stops: &[],
            near_signals: &[],
            has_crossings: false,
            node_coord: &[],
            node_flags: &[],
            node_osm: &[],
            edge_from: &[],
            edge_to: &[],
            edge_way: &[],
            edge_len: &[],
            edge_geom: &[],
            geom: &[],
            edge_climb: &[],
            geom_ele: &[],
            first_out: &[],
            arc_de: &[],
            turn_bans: &[],
            via_states: &[],
            via_turns: &[],
            via_back: &[],
            via_clones: &[],
            de_bearing: &[],
            ways: &[],
            str_offsets: &[],
            str_bytes: &[],
            meta: &[],
            snap: &[],
            edge_area: &[],
            path_names: &[],
            parks: None,
            sights: &[],
            explore_vibrant: graph::AREA_VIBRANT,
            street_context: &[],
            context_geom: &[],
            facility_facts: &[],
            way_sides: &[],
            riding_speeds: &[],
        };
        let sections = graph::section_sizes(&none).into_iter().map(|(name, _)| (name, None)).collect();
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        Ok(GraphFile { file, sections })
    }

    /// How long a section is, in bytes.
    pub fn size(&mut self, name: &str, bytes: usize) -> Result<()> {
        let s = self
            .sections
            .iter_mut()
            .find(|s| s.0 == name)
            .with_context(|| format!("graphs have no section {name}"))?;
        s.1 = Some(bytes as u64);
        Ok(())
    }

    /// Where a section starts: after the table and every section before it,
    /// each on a 64-byte boundary.
    pub fn offset(&self, name: &str) -> Result<u64> {
        let mut at = align(16 + 32 * self.sections.len() as u64);
        for &(n, len) in &self.sections {
            if n == name {
                return Ok(at);
            }
            at = align(at + len.with_context(|| format!("{n} has no length yet"))?);
        }
        bail!("graphs have no section {name}")
    }

    /// Writes `data` into a section, `first` items in. Any number of threads
    /// can write at once.
    pub fn write<T: Pod>(&self, name: &str, first: usize, data: &[T]) -> Result<()> {
        let bytes: &[u8] = bytemuck::cast_slice(data);
        let start = (first * size_of::<T>()) as u64;
        let len = self.sections.iter().find(|s| s.0 == name).and_then(|s| s.1).unwrap_or(0);
        if start + bytes.len() as u64 > len {
            bail!("{name}: {} bytes at {start} run past its {len}", bytes.len());
        }
        self.file.write_all_at(bytes, self.offset(name)? + start)?;
        Ok(())
    }

    pub fn read_flag(&self, node: u32) -> Result<u16> {
        let mut bytes = [0; 2];
        self.file.read_exact_at(&mut bytes, self.offset("node_flags")? + node as u64 * 2)?;
        Ok(u16::from_ne_bytes(bytes))
    }

    /// The table at the top of the file: each section's name, where it starts
    /// and how long it is (0 while that isn't known).
    pub fn write_table(&self) -> Result<()> {
        let mut t = Vec::with_capacity(16 + 32 * self.sections.len());
        t.extend_from_slice(MAGIC);
        t.extend_from_slice(&(self.sections.len() as u64).to_le_bytes());
        for &(name, len) in &self.sections {
            let mut n = [0u8; 16];
            n[..name.len()].copy_from_slice(name.as_bytes());
            t.extend_from_slice(&n);
            t.extend_from_slice(&self.offset(name)?.to_le_bytes());
            t.extend_from_slice(&len.unwrap_or(0).to_le_bytes());
        }
        self.file.write_all_at(&t, 0)?;
        Ok(())
    }

    /// A short-lived read mapping for a build pass, released before the next.
    ///
    /// # Safety
    /// Neither the result nor any other state may retain graph references.
    /// The pass must not overwrite or truncate the mapped sections; appending
    /// sections beyond the mapping is allowed.
    /// Graph's permanent slice type is extended only for this closure; the
    /// mapping is dropped on return, including when the pass fails.
    pub unsafe fn with_graph<T>(&mut self, pass: impl FnOnce(&Graph, &mut Self) -> Result<T>) -> Result<T> {
        let map = unsafe { memmap2::Mmap::map(&self.file)? };
        let bytes: &'static [u8] = unsafe { std::mem::transmute(&map[..]) };
        let g = graph::from_bytes(bytes)?;
        pass(&g, self)
    }

    /// Finish at the last section's end, including alignment before an empty one.
    pub fn reach_end(&self) -> Result<()> {
        let &(name, len) = self.sections.last().unwrap();
        self.file.set_len(self.offset(name)? + len.context("last section has no length")?)?;
        Ok(())
    }

    /// Makes the file reach the start of a section not written yet, so that
    /// it reads as a whole graph without it.
    pub fn reach(&self, name: &str) -> Result<()> {
        self.file.set_len(self.offset(name)?)?;
        Ok(())
    }
}
