//! Files of named sections, memory-mapped and used in place: an 8-byte magic,
//! a table of names, offsets and lengths, then each section on a 64-byte
//! boundary.

#[cfg(not(target_endian = "little"))]
compile_error!("Sidewinder binary section files require a little-endian target");

use anyhow::{Context, Result, bail, ensure};
use bytemuck::Pod;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{Seek, SeekFrom, Write};
use std::ops::{Deref, Range};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

fn validate_section_name(name: &str) -> Result<()> {
    if name.len() > 16 {
        bail!("section name {name} is longer than 16 bytes");
    }
    if name.bytes().any(|b| b == 0) {
        bail!("section name {name:?} contains NUL");
    }
    Ok(())
}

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
        ensure!(sections <= MAX_SECTIONS, "too many sections: {sections} (limit {MAX_SECTIONS})");
        let file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
        let table_bytes = (sections as u64).checked_mul(32).context("too many sections")?;
        let end = 16u64.checked_add(table_bytes).context("too many sections")?;
        Ok(Self {
            file,
            magic: *magic,
            capacity: sections,
            table: Vec::new(),
            end,
        })
    }

    /// Creates a streaming sections writer backed by a sibling [`StagedFile`]
    /// beside `dst`. Call [`StagedWriter::commit`] to publish the header, sync,
    /// and atomically rename into place.
    pub fn staged(dst: &Path, magic: &[u8; 8], sections: usize) -> Result<StagedWriter> {
        StagedWriter::new(dst, magic, sections)
    }

    /// Reserve a section for writing in place; its start is cache-line aligned.
    pub fn reserve(&mut self, name: &str, len: u64) -> Result<u64> {
        self.reserve_aligned(name, len, 64)
    }

    /// Reserve a section aligned to `align` bytes (power of two; clamped to at
    /// least 64 bytes) for writing in place.
    pub fn reserve_aligned(&mut self, name: &str, len: u64, align: u64) -> Result<u64> {
        validate_section_name(name)?;
        ensure!(align.is_power_of_two(), "section alignment {align} must be a power of two");
        if self.table.len() == self.capacity {
            bail!("excess section {name}");
        }
        if self.table.iter().any(|s| s.0 == name) {
            bail!("duplicate section name: {name}");
        }
        let mask = align.max(64) - 1;
        let off = self.end.checked_add(mask).context("section offset overflow")? & !mask;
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

/// Atomically writes the sections via a synced sibling temp file and rename;
/// returns the file's size.
pub fn write(path: &Path, magic: &[u8; 8], secs: &[(&str, &[u8])]) -> Result<u64> {
    write_atomic(path, magic, secs)
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A temporary file staged beside its destination waiting for atomic promotion
/// via [`commit`](Self::commit). Removed automatically on drop if not
/// committed.
pub struct StagedFile {
    file: Option<std::fs::File>,
    tmp: PathBuf,
    committed: bool,
}

impl StagedFile {
    /// Creates a unique read/write sibling temp file beside `dst` (`create_new`)
    /// for streaming writers. Call [`commit`](Self::commit) to sync and
    /// atomically move it into place.
    pub fn create(dst: &Path) -> Result<Self> {
        let (file, tmp) = create_sibling_temp(dst, true)?;
        Ok(Self {
            file: Some(file),
            tmp,
            committed: false,
        })
    }

    /// Returns a shared reference to the open staged file, if created via
    /// [`create`](Self::create). Supports positional I/O (`FileExt`) and
    /// short-lived memory maps.
    pub fn file(&self) -> Option<&std::fs::File> {
        self.file.as_ref()
    }

    /// Returns a mutable reference to the open staged file, if created via
    /// [`create`](Self::create).
    pub fn file_mut(&mut self) -> Option<&mut std::fs::File> {
        self.file.as_mut()
    }

    /// Path of the temporary staging file.
    pub fn path(&self) -> &Path {
        &self.tmp
    }

    /// Syncs and closes any open file handle, then atomically replaces `dst`
    /// with this staged file.
    pub fn commit(mut self, dst: &Path) -> Result<()> {
        if let Some(file) = self.file.take() {
            file.sync_all().with_context(|| format!("syncing {}", self.tmp.display()))?;
            drop(file);
        }
        std::fs::rename(&self.tmp, dst).with_context(|| format!("renaming {} to {}", self.tmp.display(), dst.display()))?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        self.file = None;
        if !self.committed {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

/// A streaming sections writer backed by an atomic sibling [`StagedFile`].
///
/// Sections are reserved on 64-byte boundaries via [`reserve`](Self::reserve),
/// populated via positional I/O on [`file`](Self::file) or whole-slice
/// [`write`](Self::write), and published atomically on [`commit`](Self::commit).
/// Dropping an uncommitted `StagedWriter` removes the temporary file without
/// touching the destination path.
pub struct StagedWriter {
    staged: StagedFile,
    dest: PathBuf,
    magic: [u8; 8],
    capacity: usize,
    table: Vec<(String, u64, u64)>,
    end: u64,
}

impl StagedWriter {
    pub fn new(dst: &Path, magic: &[u8; 8], sections: usize) -> Result<Self> {
        ensure!(sections <= MAX_SECTIONS, "too many sections: {sections} (limit {MAX_SECTIONS})");
        let table_bytes = (sections as u64).checked_mul(32).context("too many sections")?;
        let end = 16u64.checked_add(table_bytes).context("too many sections")?;
        let staged = StagedFile::create(dst)?;
        Ok(Self {
            staged,
            dest: dst.to_path_buf(),
            magic: *magic,
            capacity: sections,
            table: Vec::with_capacity(sections),
            end,
        })
    }

    /// Reserves a 64-byte-aligned section range and returns the byte offset
    /// where the section starts.
    pub fn reserve(&mut self, name: &str, len: u64) -> Result<u64> {
        self.reserve_aligned(name, len, 64)
    }

    /// Reserves a section range aligned to `align` bytes (power of two; clamped
    /// to at least 64 bytes) and returns the byte offset where it starts.
    pub fn reserve_aligned(&mut self, name: &str, len: u64, align: u64) -> Result<u64> {
        validate_section_name(name)?;
        ensure!(align.is_power_of_two(), "section alignment {align} must be a power of two");
        if self.table.len() == self.capacity {
            bail!("excess section {name}");
        }
        if self.table.iter().any(|s| s.0 == name) {
            bail!("duplicate section name: {name}");
        }
        let mask = align.max(64) - 1;
        let off = self.end.checked_add(mask).context("section offset overflow")? & !mask;
        self.end = off.checked_add(len).context("section too large")?;
        self.table.push((name.to_owned(), off, len));
        Ok(off)
    }

    /// Returns the underlying open file handle for positional writes (`FileExt`).
    pub fn file(&self) -> &std::fs::File {
        self.staged.file().expect("StagedWriter holds an open StagedFile until commit")
    }

    /// Reserves `name` and writes `bytes` into it via positional I/O.
    pub fn write(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        let off = self.reserve(name, bytes.len() as u64)?;
        if !bytes.is_empty() {
            self.file().write_all_at(bytes, off)?;
        }
        Ok(())
    }

    /// Writes the section table header, syncs the file, and atomically replaces
    /// the destination path; returns the total file size in bytes.
    pub fn commit(self) -> Result<u64> {
        if self.table.len() != self.capacity {
            bail!("not all file sections have been written ({} of {})", self.table.len(), self.capacity);
        }
        let mut header = Vec::with_capacity(16 + 32 * self.table.len());
        header.extend_from_slice(&self.magic);
        header.extend_from_slice(&(self.table.len() as u64).to_le_bytes());
        for (name, off, len) in &self.table {
            let mut n = [0u8; 16];
            n[..name.len()].copy_from_slice(name.as_bytes());
            header.extend_from_slice(&n);
            header.extend_from_slice(&off.to_le_bytes());
            header.extend_from_slice(&len.to_le_bytes());
        }
        self.file().write_all_at(&header, 0)?;
        self.file().set_len(self.end)?;
        let end = self.end;
        self.staged.commit(&self.dest)?;
        Ok(end)
    }
}

fn create_sibling_temp(dst: &Path, read: bool) -> Result<(std::fs::File, PathBuf)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut p = dst.as_os_str().to_os_string();
        p.push(format!(".partial.{pid}.{seq}"));
        let tmp = PathBuf::from(p);
        match std::fs::OpenOptions::new().read(read).write(true).create_new(true).open(&tmp) {
            Ok(f) => return Ok((f, tmp)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("creating temp file {}", tmp.display())),
        }
    }
    bail!("could not allocate unique temp file beside {}", dst.display())
}

/// Writes sections into a unique sibling temp file beside `dst` (`create_new`,
/// buffered writes, `flush`, and `sync_all`) and returns a [`StagedFile`]
/// guard plus the written byte length. Callers holding a live `Mmap` of `src`
/// can explicitly drop that mapping before calling [`StagedFile::commit`].
pub fn write_staged(dst: &Path, magic: &[u8; 8], secs: &[(&str, &[u8])]) -> Result<(StagedFile, u64)> {
    ensure!(secs.len() <= MAX_SECTIONS, "too many sections: {} (limit {MAX_SECTIONS})", secs.len());
    let table_bytes = secs.len().checked_mul(32).context("too many sections")?;
    let header_len = 16usize.checked_add(table_bytes).context("too many sections")?;
    let align = |x: usize| -> Result<usize> { Ok(x.checked_add(63).context("file size overflow")? & !63) };
    let mut offset = align(header_len)?;
    let mut seen = HashSet::with_capacity(secs.len());
    let mut table = Vec::with_capacity(secs.len());
    for (name, bytes) in secs {
        validate_section_name(name)?;
        ensure!(seen.insert(*name), "duplicate section name: {name}");
        table.push((*name, offset, bytes.len()));
        offset = align(offset.checked_add(bytes.len()).context("file size overflow")?)?;
    }
    let (file, tmp) = create_sibling_temp(dst, false)?;
    let staged = StagedFile {
        file: None,
        tmp,
        committed: false,
    };
    let mut f = std::io::BufWriter::new(file);
    f.write_all(magic)?;
    f.write_all(&(secs.len() as u64).to_le_bytes())?;
    for (name, off, len) in &table {
        let mut n = [0u8; 16];
        n[..name.len()].copy_from_slice(name.as_bytes());
        f.write_all(&n)?;
        f.write_all(&(*off as u64).to_le_bytes())?;
        f.write_all(&(*len as u64).to_le_bytes())?;
    }
    let zeroes = [0u8; 64];
    let mut at = header_len;
    for ((_, bytes), (_, off, _)) in secs.iter().zip(&table) {
        let pad = off - at;
        debug_assert!(pad < zeroes.len());
        if pad > 0 {
            f.write_all(&zeroes[..pad])?;
        }
        f.write_all(bytes)?;
        at = off + bytes.len();
    }
    f.flush()?;
    let file = f.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    drop(file);
    Ok((staged, at as u64))
}

/// Atomically writes a sections file via a synced sibling temp file and rename.
pub fn write_atomic(path: &Path, magic: &[u8; 8], secs: &[(&str, &[u8])]) -> Result<u64> {
    let (staged, bytes) = write_staged(path, magic, secs)?;
    staged.commit(path)?;
    Ok(bytes)
}

pub(crate) fn page_size() -> usize {
    static PAGE: OnceLock<usize> = OnceLock::new();
    *PAGE.get_or_init(|| {
        // SAFETY: `sysconf(_SC_PAGESIZE)` reads a process-constant OS setting.
        let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        assert!(p > 0 && (p as usize).is_power_of_two(), "sysconf(_SC_PAGESIZE) returned invalid {p}");
        p as usize
    })
}

/// The share of these mapped bytes that's in memory now, 0 to 1: whether
/// reading them would wait on the disks (mincore; the page cache counts).
pub fn resident(sections: &[&[u8]]) -> f64 {
    let page = page_size();
    let (mut total, mut present) = (0usize, 0usize);
    let mut flags = Vec::new();
    for s in sections.iter().filter(|s| !s.is_empty()) {
        let start = s.as_ptr() as usize & !(page - 1);
        let end = s.as_ptr() as usize + s.len();
        let pages = (end - start).div_ceil(page);
        flags.clear();
        flags.resize(pages, 0u8);
        // SAFETY: `start` is page-aligned, `end - start` spans the mapped slice
        // rounded to whole pages, and `flags` has length `pages` (one byte per page).
        if unsafe { libc::mincore(start as *mut libc::c_void, end - start, flags.as_mut_ptr().cast()) } != 0 {
            continue;
        }
        total += pages;
        present += flags.iter().filter(|f| *f & 1 != 0).count();
    }
    if total == 0 { 1.0 } else { present as f64 / total as f64 }
}

/// Maximum number of sections permitted in a binary sections file.
pub const MAX_SECTIONS: usize = 256;

/// Validates and parses a sections table over raw bytes with overflow-checked
/// offset and length arithmetic.
pub fn parse_table(bytes: &[u8], magic: &[u8; 8]) -> Result<Vec<(String, Range<usize>)>> {
    if bytes.len() < 16 || &bytes[..8] != magic {
        bail!("not a {} file", String::from_utf8_lossy(magic));
    }
    let count_u64 = u64::from_le_bytes(bytes[8..16].try_into()?);
    let count = usize::try_from(count_u64).context("section count exceeds address space")?;
    ensure!(count <= MAX_SECTIONS, "too many sections: {count} (limit {MAX_SECTIONS})");
    let table_bytes = count.checked_mul(32).context("section table size overflows")?;
    let table_end = 16usize.checked_add(table_bytes).context("section table size overflows")?;
    ensure!(table_end <= bytes.len(), "a truncated section table");
    let mut seen = HashSet::with_capacity(count);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let row_start = 16 + i * 32;
        let row = &bytes[row_start..row_start + 32];
        let name = std::str::from_utf8(&row[..16])
            .context("non-UTF-8 section name")?
            .trim_end_matches('\0')
            .to_string();
        ensure!(!name.contains('\0'), "invalid interior NUL in section name");
        let off = usize::try_from(u64::from_le_bytes(row[16..24].try_into()?)).context("section offset exceeds address space")?;
        let len = usize::try_from(u64::from_le_bytes(row[24..32].try_into()?)).context("section length exceeds address space")?;
        let end = off.checked_add(len).context("section offset + length overflows")?;
        ensure!(end <= bytes.len(), "section {name} runs past the end of the file");
        ensure!(seen.insert(name.clone()), "duplicate section name: {name}");
        out.push((name, off..end));
    }
    Ok(out)
}

/// Returns whether `mincore(2)` reliably reports residency for `file`.
///
/// On Linux >= 5.0 (CVE-2019-5489), `mincore(2)` masks all pages as resident
/// without error whenever the calling process neither owns the file (`euid ==
/// st_uid`) nor has write permission (`W_OK`, which also fails on read-only
/// bind mounts).
fn file_mincore_reliable(file: &std::fs::File, path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: `st` is initialized by `fstat` when it returns 0; `geteuid` is always safe.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(file.as_raw_fd(), &mut st) == 0 && st.st_uid == libc::geteuid() {
                return true;
            }
        }
        if let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) {
            // SAFETY: `cpath` is NUL-terminated; `access(..., W_OK)` checks write
            // access including read-only mounts (`EROFS`).
            return unsafe { libc::access(cpath.as_ptr(), libc::W_OK) == 0 };
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, path);
        true
    }
}

/// A memory-mapped sections file owning its `Arc<memmap2::Mmap>` alongside its
/// validated section table.
///
/// Borrowed slices returned by [`get`](Self::get) and [`get_pod`](Self::get_pod)
/// are tied to `&self`, and owned sub-slices returned by [`slice`](Self::slice)
/// retain an `Arc<Mmap>` handle, making use-after-unmap impossible in safe Rust.
pub struct MappedSections {
    map: Arc<memmap2::Mmap>,
    table: Vec<(String, Range<usize>)>,
    mincore_reliable: bool,
}

impl MappedSections {
    /// Opens, memory-maps, and validates a sections file. On any error the
    /// mapping is dropped without leaking.
    pub fn open(path: &Path, magic: &[u8; 8]) -> Result<Self> {
        let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mincore_reliable = file_mincore_reliable(&file, path);
        // SAFETY: Sidewinder treats mapped binary files as immutable snapshots
        // written atomically via temp-file rename and never modified in place
        // while mapped.
        let map = Arc::new(unsafe { memmap2::Mmap::map(&file) }.with_context(|| format!("mapping {}", path.display()))?);
        let table = parse_table(&map[..], magic).with_context(|| format!("reading {}", path.display()))?;
        Ok(Self { map, table, mincore_reliable })
    }

    /// Opens, memory-maps, and validates a sections file matching any accepted
    /// 8-byte magic header, returning the validated mapping and matched magic.
    /// On any error the mapping is dropped without leaking.
    pub fn open_any(path: &Path, magics: &[&[u8; 8]]) -> Result<(Self, [u8; 8])> {
        let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mincore_reliable = file_mincore_reliable(&file, path);
        // SAFETY: Sidewinder treats mapped binary files as immutable snapshots
        // written atomically via temp-file rename and never modified in place
        // while mapped.
        let map = Arc::new(unsafe { memmap2::Mmap::map(&file) }.with_context(|| format!("mapping {}", path.display()))?);
        if map.len() < 8 {
            bail!("reading {}: file too short for section header", path.display());
        }
        let header: [u8; 8] = map[..8].try_into().unwrap();
        let matched = magics.iter().copied().find(|m| **m == header).with_context(|| {
            let expected: Vec<_> = magics.iter().map(|m| String::from_utf8_lossy(*m).into_owned()).collect();
            format!(
                "reading {}: unsupported header ({}); expected one of {}",
                path.display(),
                String::from_utf8_lossy(&header),
                expected.join(", ")
            )
        })?;
        let table = parse_table(&map[..], matched).with_context(|| format!("reading {}", path.display()))?;
        Ok((Self { map, table, mincore_reliable }, header))
    }

    /// Whether `mincore(2)` reliably reports page residency for this mapping.
    #[inline]
    pub fn mincore_reliable(&self) -> bool {
        self.mincore_reliable
    }

    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.table.iter().find(|(n, _)| n == name).map(|(_, r)| &self.map[r.clone()])
    }

    pub fn get_pod<T: Pod>(&self, name: &str) -> Result<&[T]> {
        let bytes = self.get(name).with_context(|| format!("missing section {name}"))?;
        if bytes.is_empty() {
            return Ok(&[]);
        }
        bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("section {name}: {e:?}"))
    }

    pub fn slice<T: Pod>(&self, name: &str) -> Result<MappedSlice<T>> {
        let range = self
            .table
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, r)| r.clone())
            .with_context(|| format!("missing section {name}"))?;
        MappedSlice::from_mmap_with_mincore(Arc::clone(&self.map), range, self.mincore_reliable).with_context(|| format!("section {name}"))
    }

    pub fn bytes_slice(&self, name: &str) -> Option<MappedSlice<u8>> {
        let range = self.table.iter().find(|(n, _)| n == name).map(|(_, r)| r.clone())?;
        MappedSlice::from_mmap_with_mincore(Arc::clone(&self.map), range, self.mincore_reliable).ok()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.table.iter().map(|(n, r)| (n.as_str(), &self.map[r.clone()]))
    }

    /// Promotes this validated mapping to `'static` by leaking the `Mmap` once.
    /// Called only after all validation has succeeded, so failed loads never leak.
    pub fn into_leaked(self) -> HashMap<String, &'static [u8]> {
        let map: &'static memmap2::Mmap = match Arc::try_unwrap(self.map) {
            Ok(m) => Box::leak(Box::new(m)),
            Err(arc) => Box::leak(Box::new(arc)),
        };
        self.table.into_iter().map(|(n, r)| (n, &map[r])).collect()
    }
}

enum SliceOwner<T: Pod> {
    Static,
    Owned(Arc<[T]>),
    Mapped(Arc<memmap2::Mmap>, bool),
}

impl<T: Pod> Clone for SliceOwner<T> {
    fn clone(&self) -> Self {
        match self {
            SliceOwner::Static => SliceOwner::Static,
            SliceOwner::Owned(a) => SliceOwner::Owned(Arc::clone(a)),
            SliceOwner::Mapped(m, reliable) => SliceOwner::Mapped(Arc::clone(m), *reliable),
        }
    }
}

/// An immutable slice of `Pod` elements backed by static data, a shared
/// `Arc<[T]>`, or a validated range within an `Arc<memmap2::Mmap>`.
///
/// Cloning is O(1) (refcount bump only) and dropping releases the backing once
/// the last handle drops.
pub struct MappedSlice<T: Pod> {
    ptr: NonNull<T>,
    len: usize,
    _owner: SliceOwner<T>,
}

// SAFETY: `MappedSlice<T>` provides only shared immutable `&[T]` access to `Pod`
// data whose backing (`'static`, `Arc<[T]>`, or `Arc<Mmap>`) is thread-safe.
unsafe impl<T: Pod + Send + Sync> Send for MappedSlice<T> {}
// SAFETY: Shared access `&MappedSlice<T>` yields `&[T]`, which is `Sync` when `T: Sync`.
unsafe impl<T: Pod + Send + Sync> Sync for MappedSlice<T> {}

impl<T: Pod> MappedSlice<T> {
    pub const fn empty() -> Self {
        Self {
            ptr: NonNull::dangling(),
            len: 0,
            _owner: SliceOwner::Static,
        }
    }

    /// Raw bytes of this slice, tied to `&self`.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(self.as_slice())
    }

    pub fn from_static(slice: &'static [T]) -> Self {
        if slice.is_empty() {
            return Self::empty();
        }
        Self {
            ptr: NonNull::from(slice).cast(),
            len: slice.len(),
            _owner: SliceOwner::Static,
        }
    }

    pub fn from_vec(vec: Vec<T>) -> Self {
        if vec.is_empty() {
            return Self::empty();
        }
        let arc: Arc<[T]> = Arc::from(vec);
        let ptr = NonNull::new(arc.as_ptr().cast_mut()).expect("non-empty Arc slice is non-null");
        let len = arc.len();
        Self {
            ptr,
            len,
            _owner: SliceOwner::Owned(arc),
        }
    }

    pub fn from_mmap(map: Arc<memmap2::Mmap>, range: Range<usize>) -> Result<Self> {
        Self::from_mmap_with_mincore(map, range, true)
    }

    pub(crate) fn from_mmap_with_mincore(map: Arc<memmap2::Mmap>, range: Range<usize>, mincore_reliable: bool) -> Result<Self> {
        let bytes = map.get(range).context("mapped slice range out of bounds")?;
        if bytes.is_empty() {
            return Ok(Self::empty());
        }
        let typed: &[T] = bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("misaligned or truncated slice: {e:?}"))?;
        let ptr = NonNull::new(typed.as_ptr().cast_mut()).expect("non-empty mmap slice is non-null");
        let len = typed.len();
        Ok(Self {
            ptr,
            len,
            _owner: SliceOwner::Mapped(map, mincore_reliable),
        })
    }

    #[inline]
    pub fn as_slice(&self) -> &[T] {
        // SAFETY: `ptr` and `len` were validated at construction from either a
        // `'static` slice, an `Arc<[T]>`, or a `bytemuck::try_cast_slice` over
        // an `Arc<Mmap>`. The backing allocation is owned by `self._owner` and
        // has a stable address for at least `&self`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// Returns the underlying `Arc<Mmap>` if this slice is memory-mapped.
    pub fn mapping(&self) -> Option<&Arc<memmap2::Mmap>> {
        match &self._owner {
            SliceOwner::Mapped(m, _) => Some(m),
            SliceOwner::Static | SliceOwner::Owned(_) => None,
        }
    }

    /// Returns the backing `Mmap`'s `[base, end)` address bounds if this slice
    /// is memory-mapped (`None` for static or heap-owned slices).
    #[inline]
    pub fn mmap_bounds(&self) -> Option<(usize, usize)> {
        match &self._owner {
            SliceOwner::Mapped(m, _) => {
                let base = m.as_ptr() as usize;
                Some((base, base + m.len()))
            }
            SliceOwner::Static | SliceOwner::Owned(_) => None,
        }
    }

    /// Whether `mincore(2)` reliably reports page residency for this slice's
    /// backing mapping (`true` for non-mapped slices or non-Linux targets).
    #[inline]
    pub fn mincore_reliable(&self) -> bool {
        match &self._owner {
            SliceOwner::Mapped(_, reliable) => *reliable,
            SliceOwner::Static | SliceOwner::Owned(_) => true,
        }
    }
}

impl<T: Pod> Clone for MappedSlice<T> {
    fn clone(&self) -> Self {
        Self {
            ptr: self.ptr,
            len: self.len,
            _owner: self._owner.clone(),
        }
    }
}

impl<T: Pod> Default for MappedSlice<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T: Pod> Deref for MappedSlice<T> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: Pod> AsRef<[T]> for MappedSlice<T> {
    #[inline]
    fn as_ref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: Pod> From<Vec<T>> for MappedSlice<T> {
    fn from(v: Vec<T>) -> Self {
        Self::from_vec(v)
    }
}

impl<T: Pod> From<&'static [T]> for MappedSlice<T> {
    fn from(s: &'static [T]) -> Self {
        Self::from_static(s)
    }
}

impl<T: Pod + PartialEq> PartialEq for MappedSlice<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: Pod + Eq> Eq for MappedSlice<T> {}

impl<T: Pod + fmt::Debug> fmt::Debug for MappedSlice<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_slice().fmt(f)
    }
}

/// Maps a file and finds its sections, which live as long as the program.
/// Validates magic and section table before leaking, so failed reads never leak.
pub fn read(path: &Path, magic: &[u8; 8]) -> Result<HashMap<String, &'static [u8]>> {
    Ok(MappedSections::open(path, magic)?.into_leaked())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_section_refuses() {
        let path = std::env::temp_dir().join(format!("sidewinder-duplicate-sections-{}", std::process::id()));
        // Craft a raw sections file with two "meta" rows to verify reader validation
        // independently of writer validation.
        let mut raw = Vec::new();
        raw.extend_from_slice(b"SWTRNS04");
        raw.extend_from_slice(&2u64.to_le_bytes());
        let mut name = [0u8; 16];
        name[..4].copy_from_slice(b"meta");
        raw.extend_from_slice(&name);
        raw.extend_from_slice(&128u64.to_le_bytes());
        raw.extend_from_slice(&8u64.to_le_bytes());
        raw.extend_from_slice(&name);
        raw.extend_from_slice(&192u64.to_le_bytes());
        raw.extend_from_slice(&12u64.to_le_bytes());
        raw.resize(128, 0);
        raw.extend_from_slice(b"approved");
        raw.resize(192, 0);
        raw.extend_from_slice(b"unrestricted");
        std::fs::write(&path, &raw).unwrap();
        let error = MappedSections::open(&path, b"SWTRNS04").err().unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(format!("{error:#}").contains("duplicate section"));
    }

    #[test]
    fn parse_table_rejects_overflow_and_truncation() {
        // Count overflow (count * 32 overflows usize)
        let mut buf = Vec::new();
        buf.extend_from_slice(b"SWMAP004");
        buf.extend_from_slice(&u64::MAX.to_le_bytes());
        assert!(parse_table(&buf, b"SWMAP004").is_err());

        // Section count exceeding MAX_SECTIONS is rejected even when trailing bytes are present.
        let mut buf = Vec::new();
        buf.extend_from_slice(b"SWMAP004");
        buf.extend_from_slice(&((MAX_SECTIONS as u64) + 1).to_le_bytes());
        buf.resize(16 + (MAX_SECTIONS + 1) * 32, 0);
        assert!(parse_table(&buf, b"SWMAP004").is_err());

        // Section off + len overflow
        let mut buf = Vec::new();
        buf.extend_from_slice(b"SWMAP004");
        buf.extend_from_slice(&1u64.to_le_bytes());
        let mut name = [0u8; 16];
        name[..4].copy_from_slice(b"meta");
        buf.extend_from_slice(&name);
        buf.extend_from_slice(&(u64::MAX - 4).to_le_bytes());
        buf.extend_from_slice(&16u64.to_le_bytes());
        assert!(parse_table(&buf, b"SWMAP004").is_err());
    }

    #[test]
    fn write_atomic_validates_and_cleans_up_temp_on_error() {
        let dir = std::env::temp_dir().join(format!("sidewinder-write-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Section name > 16 bytes is rejected before creating any temp file.
        let ok_path = dir.join("ok.swmap");
        assert!(write_atomic(&ok_path, b"SWMAP005", &[("name_longer_than_16", b"x")]).is_err());
        assert!(!ok_path.exists());

        // Rename onto an existing directory fails and drops the temp file cleanly.
        let as_dir = dir.join("cannot-replace-dir");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert!(write_atomic(&as_dir, b"SWMAP005", &[("meta", b"{}")]).is_err());

        let has_partial = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".partial."));
        assert!(!has_partial, "write_atomic must remove temp file on error");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn atomic_replace_preserves_live_mapping() {
        let dir = std::env::temp_dir().join(format!("sidewinder-atomic-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("live.swmap");

        let v1_payload = vec![0x5Au8; 8192];
        write_atomic(&path, b"SWMAP005", &[("meta", b"v1"), ("data", &v1_payload)]).unwrap();
        let old_map = MappedSections::open(&path, b"SWMAP005").unwrap();
        let old_slice = old_map.bytes_slice("data").unwrap();

        // Replace with a much shorter file via write_atomic: in-place truncation would SIGBUS old_slice.
        write_atomic(&path, b"SWMAP005", &[("meta", b"v2"), ("data", b"short")]).unwrap();
        assert_eq!(old_map.get("meta"), Some(b"v1".as_slice()));
        assert_eq!(old_slice.as_slice(), v1_payload.as_slice());

        let v2_map = MappedSections::open(&path, b"SWMAP005").unwrap();
        assert_eq!(v2_map.get("meta"), Some(b"v2".as_slice()));
        assert_eq!(v2_map.get("data"), Some(b"short".as_slice()));

        // Replace again via StagedFile::create while both v1 and v2 remain mapped.
        let v3_seed = dir.join("v3-seed.swmap");
        write_atomic(&v3_seed, b"SWMAP005", &[("meta", b"v3"), ("data", b"staged")]).unwrap();
        let v3_bytes = std::fs::read(&v3_seed).unwrap();
        let mut staged = StagedFile::create(&path).unwrap();
        staged.file_mut().unwrap().write_all(&v3_bytes).unwrap();
        staged.commit(&path).unwrap();

        assert_eq!(old_map.get("meta"), Some(b"v1".as_slice()));
        assert_eq!(old_slice.as_slice(), v1_payload.as_slice());
        assert_eq!(v2_map.get("meta"), Some(b"v2".as_slice()));
        assert_eq!(v2_map.get("data"), Some(b"short".as_slice()));

        let v3_map = MappedSections::open(&path, b"SWMAP005").unwrap();
        assert_eq!(v3_map.get("meta"), Some(b"v3".as_slice()));
        assert_eq!(v3_map.get("data"), Some(b"staged".as_slice()));

        let has_partial = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".partial."));
        assert!(!has_partial, "committed staged files must leave no partial files behind");

        drop((v3_map, v2_map, old_slice, old_map));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn staged_file_drops_temp_without_touching_destination() {
        let dir = std::env::temp_dir().join(format!("sidewinder-staged-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let dst = dir.join("existing.swmap");
        std::fs::write(&dst, b"original-bytes").unwrap();

        let tmp_path = {
            let mut staged = StagedFile::create(&dst).unwrap();
            let tmp = staged.path().to_path_buf();
            assert!(tmp.exists());
            staged.file_mut().unwrap().write_all(b"partial-uncommitted").unwrap();
            tmp
        };

        assert!(!tmp_path.exists(), "dropping uncommitted StagedFile must remove temp file");
        assert_eq!(std::fs::read(&dst).unwrap(), b"original-bytes");

        // Failing commit (destination is a directory) also removes the staged temp file.
        let as_dir = dir.join("dir-target");
        std::fs::create_dir_all(&as_dir).unwrap();
        let mut staged = StagedFile::create(&as_dir).unwrap();
        let failed_tmp = staged.path().to_path_buf();
        staged.file_mut().unwrap().write_all(b"cannot-commit").unwrap();
        assert!(staged.commit(&as_dir).is_err());
        assert!(!failed_tmp.exists(), "failed commit must remove temp file");
        assert!(as_dir.is_dir());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn writers_reject_duplicate_and_nul_section_names() {
        let dir = std::env::temp_dir().join(format!("sidewinder-writer-validate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let dst = dir.join("bad.swmap");
        let dup_err = write_atomic(&dst, b"SWMAP005", &[("meta", b"1"), ("meta", b"2")]).unwrap_err();
        assert!(format!("{dup_err:#}").contains("duplicate section"));
        assert!(write_staged(&dst, b"SWMAP005", &[("meta", b"1"), ("meta", b"2")]).is_err());
        assert!(write(&dst, b"SWMAP005", &[("meta", b"1"), ("meta", b"2")]).is_err());

        let nul_err = write_atomic(&dst, b"SWMAP005", &[("me\0ta", b"1")]).unwrap_err();
        assert!(format!("{nul_err:#}").contains("NUL"));
        assert!(write_atomic(&dst, b"SWMAP005", &[("meta\0", b"1")]).is_err());
        assert!(write_staged(&dst, b"SWMAP005", &[("me\0ta", b"1")]).is_err());
        assert!(write(&dst, b"SWMAP005", &[("meta\0", b"1")]).is_err());
        assert!(!dst.exists());

        // Exceeding MAX_SECTIONS is rejected.
        let too_many_names: Vec<String> = (0..=MAX_SECTIONS).map(|i| format!("s{i}")).collect();
        let too_many: Vec<(&str, &[u8])> = too_many_names.iter().map(|s| (s.as_str(), b"".as_slice())).collect();
        assert!(write_atomic(&dst, b"SWMAP005", &too_many).is_err());

        // Streaming Writer rejects NUL bytes, duplicate names, >16-byte names, and excess sections.
        let writer_path = dir.join("stream.swmap");
        assert!(Writer::new(&writer_path, b"SWMAP005", MAX_SECTIONS + 1).is_err());
        let mut w = Writer::new(&writer_path, b"SWMAP005", 2).unwrap();
        assert!(w.reserve("me\0ta", 4).is_err());
        assert!(w.reserve("meta\0", 4).is_err());
        assert!(w.reserve("name_longer_than_16", 4).is_err());
        w.write("meta", b"ok").unwrap();
        let dup_stream_err = w.reserve("meta", 4).unwrap_err();
        assert!(format!("{dup_stream_err:#}").contains("duplicate section"));
        w.write("other", b"ok").unwrap();
        assert!(w.reserve("third", 4).is_err());
        w.finish().unwrap();

        let has_partial = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".partial."));
        assert!(!has_partial);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn staged_writer_is_byte_identical_to_write_atomic_and_cleans_up_on_drop() {
        let dir = std::env::temp_dir().join(format!("sidewinder-staged-writer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p_atomic = dir.join("atomic.sw");
        let p_staged = dir.join("staged.sw");
        let payload_a: Vec<u8> = (0..137u8).collect();
        let payload_b: Vec<u8> = vec![0xAB; 4099];
        let payload_empty: &[u8] = &[];
        let payload_meta = b"{\"ok\":true}";

        let sz_atomic = write_atomic(
            &p_atomic,
            b"SWTTCH01",
            &[("a", &payload_a), ("b", &payload_b), ("empty", payload_empty), ("meta", payload_meta)],
        )
        .unwrap();

        let mut sw = Writer::staged(&p_staged, b"SWTTCH01", 4).unwrap();
        let off_a = sw.reserve("a", payload_a.len() as u64).unwrap();
        sw.file().write_all_at(&payload_a, off_a).unwrap();
        let off_b = sw.reserve("b", payload_b.len() as u64).unwrap();
        sw.file().write_all_at(&payload_b[..1000], off_b).unwrap();
        sw.file().write_all_at(&payload_b[1000..], off_b + 1000).unwrap();
        sw.write("empty", payload_empty).unwrap();
        sw.write("meta", payload_meta).unwrap();
        let sz_staged = sw.commit().unwrap();

        assert_eq!(sz_staged, sz_atomic);
        assert_eq!(std::fs::read(&p_staged).unwrap(), std::fs::read(&p_atomic).unwrap());

        // Dropping an uncommitted StagedWriter must remove its temp file and preserve existing dst.
        {
            let mut aborted = Writer::staged(&p_staged, b"SWTTCH01", 2).unwrap();
            aborted.write("a", b"corrupt").unwrap();
        }
        assert_eq!(std::fs::read(&p_staged).unwrap(), std::fs::read(&p_atomic).unwrap());
        let has_partial = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".partial."));
        assert!(!has_partial);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reserve_aligned_and_open_any_dual_magic() {
        let dir = std::env::temp_dir().join(format!("sidewinder-aligned-open-any-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p_v2 = dir.join("v2.tt");
        let mut sw = Writer::staged(&p_v2, b"SWTTCH02", 3).unwrap();
        assert!(sw.reserve_aligned("bad_zero", 16, 0).is_err());
        assert!(sw.reserve_aligned("bad_nonpow2", 16, 3000).is_err());
        sw.write("hdr", &[1u8; 16]).unwrap();
        let rec_payload = vec![0xCDu8; 8192];
        let rec_off = sw.reserve_aligned("records", rec_payload.len() as u64, 4096).unwrap();
        assert_eq!(rec_off % 4096, 0, "records section must be 4 KiB-aligned on disk");
        sw.file().write_all_at(&rec_payload, rec_off).unwrap();
        sw.write("meta", b"{\"format\":2}").unwrap();
        sw.commit().unwrap();

        let (mapped, magic) = MappedSections::open_any(&p_v2, &[b"SWTTCH01", b"SWTTCH02"]).unwrap();
        assert_eq!(&magic, b"SWTTCH02");
        let rec = mapped.bytes_slice("records").unwrap();
        assert_eq!(rec.as_ptr() as usize % 4096, 0, "mapped records slice must be 4 KiB-aligned");
        assert_eq!(rec.as_slice(), rec_payload.as_slice());
        assert_eq!(mapped.get("meta"), Some(b"{\"format\":2}".as_slice()));

        // Reject unsupported magic cleanly.
        assert!(MappedSections::open_any(&p_v2, &[b"SWTTCH01"]).is_err());

        drop((rec, mapped));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
