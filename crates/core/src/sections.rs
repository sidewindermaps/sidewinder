//! Files of named sections, memory-mapped and used in place: the graph's own
//! layout (an 8-byte magic, a table of names, offsets and lengths, then each
//! section on a 64-byte boundary), for the files that sit beside a graph.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

/// A section at a time, without keeping the whole file in memory.
pub struct Writer {
    file: std::fs::File,
    magic: [u8; 8],
    capacity: usize,
    table: Vec<(String, u64, u64)>,
    end: u64,
}

impl Writer {
    pub fn new(path: &Path, magic: &[u8; 8], sections: usize) -> Result<Self> {
        let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
        Ok(Self {
            file,
            magic: *magic,
            capacity: sections,
            table: Vec::new(),
            end: 16 + sections as u64 * 32,
        })
    }

    /// Reserve a section for writing in place; its start is cache-line aligned.
    pub fn reserve(&mut self, name: &str, len: u64) -> Result<u64> {
        if name.len() > 16 || self.table.len() == self.capacity || self.table.iter().any(|s| s.0 == name) {
            bail!("invalid or excess section {name}");
        }
        let off = (self.end + 63) & !63;
        self.end = off.checked_add(len).context("section too large")?;
        self.file.set_len(self.end)?;
        self.table.push((name.to_owned(), off, len));
        Ok(off)
    }

    pub fn file(&self) -> &std::fs::File {
        &self.file
    }

    pub fn write(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        let off = self.reserve(name, bytes.len() as u64)?;
        self.file.seek(SeekFrom::Start(off))?;
        self.file.write_all(bytes)?;
        Ok(())
    }

    /// Publish the section table only after every section has been written.
    pub fn finish(&mut self) -> Result<u64> {
        if self.table.len() != self.capacity {
            bail!("not all file sections have been written");
        }
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&self.magic)?;
        self.file.write_all(&(self.table.len() as u64).to_le_bytes())?;
        for (name, off, len) in &self.table {
            let mut n = [0u8; 16];
            n[..name.len()].copy_from_slice(name.as_bytes());
            self.file.write_all(&n)?;
            self.file.write_all(&off.to_le_bytes())?;
            self.file.write_all(&len.to_le_bytes())?;
        }
        self.file.sync_all()?;
        Ok(self.end)
    }
}

/// Writes the sections; returns the file's size.
pub fn write(path: &Path, magic: &[u8; 8], secs: &[(&str, &[u8])]) -> Result<u64> {
    let header_len = 16 + secs.len() * 32;
    let align = |x: usize| (x + 63) & !63;
    let mut offset = align(header_len);
    let mut table = Vec::new();
    for (name, bytes) in secs {
        if name.len() > 16 {
            bail!("section name {name} is longer than 16 bytes");
        }
        table.push((*name, offset, bytes.len()));
        offset = align(offset + bytes.len());
    }
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?);
    f.write_all(magic)?;
    f.write_all(&(secs.len() as u64).to_le_bytes())?;
    for (name, off, len) in &table {
        let mut n = [0u8; 16];
        n[..name.len()].copy_from_slice(name.as_bytes());
        f.write_all(&n)?;
        f.write_all(&(*off as u64).to_le_bytes())?;
        f.write_all(&(*len as u64).to_le_bytes())?;
    }
    let mut at = header_len;
    for ((_, bytes), (_, off, _)) in secs.iter().zip(&table) {
        f.write_all(&vec![0u8; off - at])?;
        f.write_all(bytes)?;
        at = off + bytes.len();
    }
    f.flush()?;
    Ok(at as u64)
}

/// The share of these mapped bytes that's in memory now, 0 to 1: whether
/// reading them would wait on the disks (mincore; the page cache counts).
pub fn resident(sections: &[&[u8]]) -> f64 {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let (mut total, mut present) = (0usize, 0usize);
    let mut flags = Vec::new();
    for s in sections.iter().filter(|s| !s.is_empty()) {
        let start = s.as_ptr() as usize & !(page - 1);
        let end = s.as_ptr() as usize + s.len();
        let pages = (end - start).div_ceil(page);
        flags.clear();
        flags.resize(pages, 0u8);
        if unsafe { libc::mincore(start as *mut libc::c_void, end - start, flags.as_mut_ptr().cast()) } != 0 {
            continue;
        }
        total += pages;
        present += flags.iter().filter(|f| *f & 1 != 0).count();
    }
    if total == 0 { 1.0 } else { present as f64 / total as f64 }
}

/// Maps a file and finds its sections, which live as long as the program.
pub fn read(path: &Path, magic: &[u8; 8]) -> Result<HashMap<String, &'static [u8]>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let map: &'static memmap2::Mmap = Box::leak(Box::new(unsafe { memmap2::Mmap::map(&file)? }));
    table(path, &map[..], magic)
}

/// A mapping and its sections by name (`read_mapped`).
pub type Mapped = (std::sync::Arc<memmap2::Mmap>, HashMap<String, &'static [u8]>);

/// Maps a file and finds its sections, which live as long as the mapping
/// returned: the slices claim `'static`, so whoever keeps them keeps the
/// mapping too, and drops it only after them (a file the server makes and
/// later deletes, #87 milestone 6: a leaked mapping would keep its disk).
pub fn read_mapped(path: &Path, magic: &[u8; 8]) -> Result<Mapped> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let map = std::sync::Arc::new(unsafe { memmap2::Mmap::map(&file)? });
    // SAFETY: the bytes stay mapped while `map` lives; the caller keeps it
    // beside every slice taken from them.
    let bytes: &'static [u8] = unsafe { std::slice::from_raw_parts(map.as_ptr(), map.len()) };
    let found = table(path, bytes, magic)?;
    Ok((map, found))
}

/// A sections file's table, over its bytes.
fn table(path: &Path, bytes: &'static [u8], magic: &[u8; 8]) -> Result<HashMap<String, &'static [u8]>> {
    if bytes.len() < 16 || &bytes[..8] != magic {
        bail!("{} isn't a {} file", path.display(), String::from_utf8_lossy(magic));
    }
    let count = u64::from_le_bytes(bytes[8..16].try_into()?) as usize;
    let mut found = HashMap::new();
    for i in 0..count {
        let row = bytes.get(16 + i * 32..16 + (i + 1) * 32).context("a truncated section table")?;
        let name = std::str::from_utf8(&row[..16])?.trim_end_matches('\0').to_string();
        let off = u64::from_le_bytes(row[16..24].try_into()?) as usize;
        let len = u64::from_le_bytes(row[24..32].try_into()?) as usize;
        anyhow::ensure!(!found.contains_key(&name), "duplicate section name: {name}");
        found.insert(name, bytes.get(off..off + len).context("a section past the end of the file")?);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    #[test]
    fn duplicate_section_refuses() {
        let path = std::env::temp_dir().join(format!("sidewinder-duplicate-sections-{}", std::process::id()));
        super::write(&path, b"BYWAYT01", &[("meta", b"approved"), ("meta", b"unrestricted")]).unwrap();
        let error = super::read(&path, b"BYWAYT01").unwrap_err();
        std::fs::remove_file(path).unwrap();
        assert!(error.to_string().contains("duplicate section"));
    }
}
