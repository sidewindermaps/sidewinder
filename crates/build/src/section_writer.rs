//! Writing a graph file a section at a time, as the build finishes each, so
//! the whole graph never has to be in memory: the US graph is about 15 GB.
//! The bytes are `graph::save`'s, and the fixture test holds the two to that.

use anyhow::{Context, Result, bail};
use bytemuck::Pod;
use sidewinder_core::graph::{self, FORMAT, FORMAT_V5, Graph};
use sidewinder_core::sections::StagedFile;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const _: () = assert!(
    FORMAT == 4 && FORMAT_V5 == 5,
    "a new graph format: check MAGIC and section layout against graph::save"
);

pub(crate) struct GraphFile {
    staged: StagedFile,
    dest: PathBuf,
    magic: &'static [u8; 8],
    /// The sections in the file's order (core's), each with its length in
    /// bytes once that's known.
    sections: Vec<(&'static str, Option<u64>)>,
}

fn align(x: u64) -> u64 {
    (x + 63) & !63
}

impl GraphFile {
    pub(crate) fn create_with_format(path: &Path, format: u32) -> Result<GraphFile> {
        let (magic, names) = match format {
            FORMAT => (graph::MAGIC, graph::SECTION_NAMES),
            FORMAT_V5 => (graph::MAGIC_V5, graph::SECTION_NAMES_V5),
            _ => bail!("unsupported graph format {format} (expected 4 or 5)"),
        };
        let sections = names.iter().map(|&name| (name, None)).collect();
        let staged = StagedFile::create(path).with_context(|| format!("creating {}", path.display()))?;
        Ok(GraphFile {
            staged,
            dest: path.to_path_buf(),
            magic,
            sections,
        })
    }

    fn file(&self) -> &File {
        self.staged.file().expect("GraphFile holds an open StagedFile until finish")
    }

    /// How long a section is, in bytes.
    pub(crate) fn size(&mut self, name: &str, bytes: usize) -> Result<()> {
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
    pub(crate) fn offset(&self, name: &str) -> Result<u64> {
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
    pub(crate) fn write<T: Pod>(&self, name: &str, first: usize, data: &[T]) -> Result<()> {
        let bytes: &[u8] = bytemuck::cast_slice(data);
        let start = (first * size_of::<T>()) as u64;
        let len = self.sections.iter().find(|s| s.0 == name).and_then(|s| s.1).unwrap_or(0);
        if start + bytes.len() as u64 > len {
            bail!("{name}: {} bytes at {start} run past its {len}", bytes.len());
        }
        self.file().write_all_at(bytes, self.offset(name)? + start)?;
        Ok(())
    }

    /// Reads `data` from a section, `first` items in. Safe to call concurrently
    /// with writes to disjoint ranges of the same section.
    pub(crate) fn read<T: Pod>(&self, name: &str, first: usize, data: &mut [T]) -> Result<()> {
        let bytes: &mut [u8] = bytemuck::cast_slice_mut(data);
        let start = (first * size_of::<T>()) as u64;
        let len = self.sections.iter().find(|s| s.0 == name).and_then(|s| s.1).unwrap_or(0);
        if start + bytes.len() as u64 > len {
            bail!("{name}: read of {} bytes at {start} runs past its {len}", bytes.len());
        }
        self.file().read_exact_at(bytes, self.offset(name)? + start)?;
        Ok(())
    }

    pub(crate) fn read_flag(&self, node: u32) -> Result<u32> {
        let mut bytes = [0; 4];
        self.file().read_exact_at(&mut bytes, self.offset("node_flags")? + node as u64 * 4)?;
        Ok(u32::from_le_bytes(bytes))
    }

    /// The table at the top of the file: each section's name, where it starts
    /// and how long it is (0 while that isn't known).
    pub(crate) fn write_table(&self) -> Result<()> {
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
        self.file().write_all_at(&t, 0)?;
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
    pub(crate) unsafe fn with_graph<T>(&mut self, pass: impl FnOnce(&Graph) -> Result<T>) -> Result<T> {
        // SAFETY: `self.file()` is an exclusive staged build file not mutated
        // during this read-only pass; the mapping is dropped before
        // `with_graph` returns.
        let map = unsafe { memmap2::Mmap::map(self.file())? };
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
    pub(crate) fn reach_end(&self) -> Result<()> {
        let &(name, len) = self.sections.last().expect("graph format always defines sections");
        self.file().set_len(self.offset(name)? + len.context("last section has no length")?)?;
        Ok(())
    }

    /// Makes the file reach the start of a section not written yet, so that
    /// it reads as a whole graph without it.
    pub(crate) fn reach(&self, name: &str) -> Result<()> {
        self.file().set_len(self.offset(name)?)?;
        Ok(())
    }

    /// Syncs the staged graph file to disk and atomically replaces the
    /// destination path. Dropping a `GraphFile` without calling `finish`
    /// removes the temporary file and leaves any existing destination file
    /// untouched.
    pub(crate) fn finish(self) -> Result<()> {
        self.staged.commit(&self.dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncommitted_graph_file_drops_temp_without_touching_existing() {
        let dir = std::env::temp_dir().join(format!("sidewinder-graphfile-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("graph.swmap");
        std::fs::write(&path, b"existing-graph").unwrap();

        {
            let mut gf = GraphFile::create_with_format(&path, FORMAT_V5).unwrap();
            gf.size("node_coord", 8).unwrap();
            gf.write("node_coord", 0, &[[1i32, 2i32]]).unwrap();
            // Dropped without calling finish().
        }

        assert_eq!(std::fs::read(&path).unwrap(), b"existing-graph");
        let has_partial = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".partial."));
        assert!(!has_partial, "dropped GraphFile must remove its staged temp file");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finish_atomically_promotes_staged_graph_file() {
        let dir = std::env::temp_dir().join(format!("sidewinder-graphfile-finish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("graph.swmap");
        std::fs::write(&path, b"old-graph").unwrap();

        let mut gf = GraphFile::create_with_format(&path, FORMAT_V5).unwrap();
        for &name in graph::SECTION_NAMES_V5 {
            gf.size(name, 0).unwrap();
        }
        gf.size("meta", 2).unwrap();
        gf.write("meta", 0, b"{}").unwrap();
        gf.reach_end().unwrap();
        gf.write_table().unwrap();
        // Before finish(), the existing file is untouched.
        assert_eq!(std::fs::read(&path).unwrap(), b"old-graph");
        gf.finish().unwrap();

        let secs = sidewinder_core::sections::MappedSections::open(&path, graph::MAGIC_V5).unwrap();
        assert_eq!(secs.get("meta"), Some(b"{}".as_slice()));
        let has_partial = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".partial."));
        assert!(!has_partial);

        drop(secs);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
