//! Writing a graph file a section at a time, as the build finishes each, so
//! the whole graph never has to be in memory: the US graph is about 15 GB.
//! The bytes are `graph::save`'s, and the fixture test holds the two to that.

use anyhow::{Context, Result, bail};
use bytemuck::Pod;
use sidewinder_core::graph::{self, FORMAT, FORMAT_V5, Graph};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

const _: () = assert!(
    FORMAT == 4 && FORMAT_V5 == 5,
    "a new graph format: check MAGIC and section layout against graph::save"
);

pub struct GraphFile {
    file: File,
    magic: &'static [u8; 8],
    /// The sections in the file's order (core's), each with its length in
    /// bytes once that's known.
    sections: Vec<(&'static str, Option<u64>)>,
}

fn align(x: u64) -> u64 {
    (x + 63) & !63
}

impl GraphFile {
    pub fn create_with_format(path: &Path, format: u32) -> Result<GraphFile> {
        let (magic, names) = match format {
            FORMAT => (graph::MAGIC, graph::SECTION_NAMES),
            FORMAT_V5 => (graph::MAGIC_V5, graph::SECTION_NAMES_V5),
            _ => bail!("unsupported graph format {format} (expected 4 or 5)"),
        };
        let sections = names.iter().map(|&name| (name, None)).collect();
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        Ok(GraphFile { file, magic, sections })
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

    /// Reads `data` from a section, `first` items in. Safe to call concurrently
    /// with writes to disjoint ranges of the same section.
    pub fn read<T: Pod>(&self, name: &str, first: usize, data: &mut [T]) -> Result<()> {
        let bytes: &mut [u8] = bytemuck::cast_slice_mut(data);
        let start = (first * size_of::<T>()) as u64;
        let len = self.sections.iter().find(|s| s.0 == name).and_then(|s| s.1).unwrap_or(0);
        if start + bytes.len() as u64 > len {
            bail!("{name}: read of {} bytes at {start} runs past its {len}", bytes.len());
        }
        self.file.read_exact_at(bytes, self.offset(name)? + start)?;
        Ok(())
    }

    pub fn read_flag(&self, node: u32) -> Result<u32> {
        let mut bytes = [0; 4];
        self.file.read_exact_at(&mut bytes, self.offset("node_flags")? + node as u64 * 4)?;
        Ok(u32::from_le_bytes(bytes))
    }

    /// The table at the top of the file: each section's name, where it starts
    /// and how long it is (0 while that isn't known).
    pub fn write_table(&self) -> Result<()> {
        let mut t = Vec::with_capacity(16 + 32 * self.sections.len());
        t.extend_from_slice(self.magic);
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

    /// A short-lived read-only mapping for a build pass, released before any
    /// subsequent file writes. Taking `&mut self` prevents mutating or
    /// truncating the backing file through this `GraphFile` while mapped.
    ///
    /// # Safety
    /// Neither the return value nor any side-channel state may retain references
    /// borrowed from the temporary `&Graph`. No concurrent process may modify or
    /// truncate the temporary build file while mapped.
    pub unsafe fn with_graph<T>(&mut self, pass: impl FnOnce(&Graph) -> Result<T>) -> Result<T> {
        // SAFETY: `self.file` is an exclusive build output file not mutated during
        // this read-only pass; the mapping is dropped before `with_graph` returns.
        let map = unsafe { memmap2::Mmap::map(&self.file)? };
        // SAFETY: `Graph` stores `&'static [T]` fields; this temporary view is
        // passed only as `&Graph` into `pass` and dropped before `map` unmaps.
        // Callers guarantee no reference escapes `pass`.
        let bytes: &'static [u8] = unsafe { std::mem::transmute::<&[u8], &'static [u8]>(&map[..]) };
        let g = graph::from_bytes_partial(bytes)?;
        let result = pass(&g);
        drop(g);
        drop(map);
        result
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
