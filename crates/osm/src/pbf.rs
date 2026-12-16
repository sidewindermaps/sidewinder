//! Reading an extract's blocks on every core, without osmpbf's copies and
//! per-element vectors: blobs are read with pread into a thread's buffer,
//! inflated into another, and the PrimitiveBlock's fields are read in place
//! (protobuf by hand: the string table as slices, packed fields walked as
//! they're needed).
//!
//! [`Pbf::open`] finds every blob; [`Pbf::each`] runs a function on each
//! block of a range on every core, results in order; a [`Block`] gives its
//! nodes, ways and relations, their tags as string-table indexes
//! ([`Block::strings`] reads them). Coordinates are osmium's: 1e-7 degrees.
//!
//! On a sorted extract (nodes, then ways, then relations, each by id, as
//! Geofabrik's are and as `osmium export` requires), [`Pbf::ranges`] finds
//! the blocks holding each kind by a binary search, so each pass unpacks
//! only those; [`check_order`] confirms the ids rise.

use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use std::cell::RefCell;
use std::fs::File;
use std::io::{BufReader, Read};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Ty {
    Node = 0,
    Way = 1,
    Relation = 2,
}

/// A protobuf reader over a slice.
#[derive(Clone, Copy, Debug)]
pub struct Pb<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Pb<'a> {
    pub fn new(b: &'a [u8]) -> Pb<'a> {
        Pb { b, i: 0 }
    }

    pub fn done(&self) -> bool {
        self.i >= self.b.len()
    }

    #[inline]
    pub fn varint(&mut self) -> Result<u64> {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let Some(&byte) = self.b.get(self.i) else {
                bail!("a varint past the end of a message")
            };
            self.i += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(v);
            }
            shift += 7;
            if shift > 63 {
                bail!("a varint too long");
            }
        }
    }

    #[inline]
    pub fn zigzag(&mut self) -> Result<i64> {
        let v = self.varint()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }

    /// The next field's number and wire type, or None at the end.
    #[inline]
    pub fn key(&mut self) -> Result<Option<(u32, u8)>> {
        if self.done() {
            return Ok(None);
        }
        let k = self.varint()?;
        Ok(Some(((k >> 3) as u32, (k & 7) as u8)))
    }

    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = usize::try_from(self.varint()?).context("a field length overflows usize")?;
        let end = self
            .i
            .checked_add(n)
            .filter(|&e| e <= self.b.len())
            .context("a field past the end of a message")?;
        let s = &self.b[self.i..end];
        self.i = end;
        Ok(s)
    }

    pub fn skip(&mut self, wire: u8) -> Result<()> {
        match wire {
            0 => {
                self.varint()?;
            }
            1 => {
                self.i = self.i.checked_add(8).context("a field past the end of a message")?;
            }
            2 => {
                self.bytes()?;
            }
            5 => {
                self.i = self.i.checked_add(4).context("a field past the end of a message")?;
            }
            _ => bail!("protobuf wire type {wire} isn't supported"),
        }
        if self.i > self.b.len() {
            bail!("a field past the end of a message");
        }
        Ok(())
    }
}

/// A packed (or single) repeated varint field, walked lazily.
#[derive(Clone, Copy, Debug, Default)]
pub struct Packed<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Packed<'a> {
    fn of(b: &'a [u8]) -> Packed<'a> {
        Packed { b, i: 0 }
    }

    /// The next value, None at the field's end, or the decoding error: a
    /// varint cut short is the extract's fault, never the field's end
    /// (osmium refuses such a block).
    #[inline]
    pub fn next_u64(&mut self) -> Result<Option<u64>> {
        if self.i >= self.b.len() {
            return Ok(None);
        }
        let mut p = Pb { b: self.b, i: self.i };
        let v = p.varint()?;
        self.i = p.i;
        Ok(Some(v))
    }

    #[inline]
    pub fn next_sint(&mut self) -> Result<Option<i64>> {
        Ok(self.next_u64()?.map(|v| ((v >> 1) as i64) ^ -((v & 1) as i64)))
    }

    pub fn is_empty(&self) -> bool {
        self.i >= self.b.len()
    }
}

/// A block's string table, each string checked as UTF-8 once.
#[derive(Debug)]
pub struct Strings<'a>(Vec<Option<&'a str>>);

impl<'a> Strings<'a> {
    /// The string at `i`; an index past the table or a string that isn't
    /// UTF-8 is an error (osmium's export refuses non-UTF-8 strings as well).
    #[inline]
    pub fn get(&self, i: u64) -> Result<&'a str> {
        match usize::try_from(i).ok().and_then(|idx| self.0.get(idx)) {
            Some(Some(s)) => Ok(s),
            Some(None) => bail!("a tag or role that isn't UTF-8 (string {i})"),
            None => bail!("string index {i} past the block's table"),
        }
    }

    /// The string at `i` if it is one.
    #[inline]
    pub fn try_get(&self, i: u64) -> Option<&'a str> {
        usize::try_from(i).ok().and_then(|idx| self.0.get(idx)).copied().flatten()
    }
}

/// Tag key and value indexes, in step.
#[derive(Clone, Copy, Debug, Default)]
pub struct TagIdx<'a> {
    keys: Packed<'a>,
    vals: Packed<'a>,
}

impl Iterator for TagIdx<'_> {
    type Item = Result<(u64, u64)>;
    #[inline]
    fn next(&mut self) -> Option<Result<(u64, u64)>> {
        match (self.keys.next_u64(), self.vals.next_u64()) {
            (Ok(None), Ok(None)) => None,
            (Ok(Some(k)), Ok(Some(v))) => Some(Ok((k, v))),
            (Err(e), _) | (_, Err(e)) => Some(Err(e)),
            _ => Some(Err(anyhow::anyhow!("an object's tag keys and values differ in number"))),
        }
    }
}

/// Dense nodes' tags: key, value, ..., 0.
#[derive(Clone, Copy, Debug, Default)]
pub struct DenseTags<'a> {
    kv: Packed<'a>,
}

/// A node's tags, from a dense group or a plain node.
#[derive(Clone, Copy, Debug)]
pub enum NodeTags<'a> {
    Dense(DenseTags<'a>),
    Plain(TagIdx<'a>),
}

impl Iterator for NodeTags<'_> {
    type Item = Result<(u64, u64)>;
    #[inline]
    fn next(&mut self) -> Option<Result<(u64, u64)>> {
        match self {
            NodeTags::Dense(d) => d.next(),
            NodeTags::Plain(p) => p.next(),
        }
    }
}

impl Iterator for DenseTags<'_> {
    type Item = Result<(u64, u64)>;
    #[inline]
    fn next(&mut self) -> Option<Result<(u64, u64)>> {
        match self.kv.next_u64() {
            Err(e) => Some(Err(e)),
            Ok(None | Some(0)) => None,
            Ok(Some(k)) => match self.kv.next_u64() {
                Ok(Some(v)) => Some(Ok((k, v))),
                Ok(None) => Some(Err(anyhow::anyhow!("a dense node's tag key without a value"))),
                Err(e) => Some(Err(e)),
            },
        }
    }
}

#[derive(Debug)]
pub struct Block<'a> {
    pub strings: Strings<'a>,
    granularity: i64,
    lat_offset: i64,
    lon_offset: i64,
    groups: Vec<&'a [u8]>,
}

#[derive(Debug)]
pub struct Way<'a> {
    pub id: i64,
    pub tags: TagIdx<'a>,
    pub refs: Packed<'a>,
}

#[derive(Debug)]
pub struct Member {
    pub kind: Ty,
    pub id: i64,
    pub role: u64,
}

#[derive(Debug)]
pub struct Relation<'a> {
    pub id: i64,
    pub tags: TagIdx<'a>,
    roles: Packed<'a>,
    memids: Packed<'a>,
    types: Packed<'a>,
}

impl Relation<'_> {
    pub fn members(&self) -> impl Iterator<Item = Result<Member>> + '_ {
        let (mut roles, mut memids, mut types) = (self.roles, self.memids, self.types);
        let mut id = 0i64;
        let mut done = false;
        std::iter::from_fn(move || {
            if done {
                return None;
            }
            let next = (roles.next_u64(), memids.next_sint(), types.next_u64());
            let (role, d, t) = match next {
                (Ok(None), Ok(None), Ok(None)) => return None,
                (Ok(Some(r)), Ok(Some(d)), Ok(Some(t))) => (r, d, t),
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                    done = true;
                    return Some(Err(e));
                }
                _ => {
                    done = true;
                    return Some(Err(anyhow::anyhow!("a relation's member lists differ in length")));
                }
            };
            id = match id.checked_add(d) {
                Some(v) => v,
                None => {
                    done = true;
                    return Some(Err(anyhow::anyhow!("a relation member id overflows i64")));
                }
            };
            let kind = match t {
                0 => Ty::Node,
                1 => Ty::Way,
                2 => Ty::Relation,
                _ => {
                    done = true;
                    return Some(Err(anyhow::anyhow!("an unknown member type {t}")));
                }
            };
            Some(Ok(Member { kind, id, role }))
        })
    }
}

fn group_kind(g: &[u8]) -> Result<Option<Ty>> {
    let mut p = Pb::new(g);
    while let Some((f, w)) = p.key()? {
        match f {
            1 | 2 => return Ok(Some(Ty::Node)),
            3 => return Ok(Some(Ty::Way)),
            4 => return Ok(Some(Ty::Relation)),
            _ => p.skip(w)?,
        }
    }
    Ok(None)
}

impl<'a> Block<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Block<'a>> {
        let mut p = Pb::new(data);
        let mut strings = Vec::new();
        let mut groups = Vec::new();
        let (mut granularity, mut lat_offset, mut lon_offset) = (100i64, 0i64, 0i64);
        while let Some((f, w)) = p.key()? {
            match (f, w) {
                (1, 2) => {
                    let mut t = Pb::new(p.bytes()?);
                    while let Some((f, w)) = t.key()? {
                        if f == 1 && w == 2 {
                            strings.push(std::str::from_utf8(t.bytes()?).ok());
                        } else {
                            t.skip(w)?;
                        }
                    }
                }
                (2, 2) => groups.push(p.bytes()?),
                (17, 0) => granularity = p.varint()? as i64,
                (19, 0) => lat_offset = p.varint()? as i64,
                (20, 0) => lon_offset = p.varint()? as i64,
                _ => p.skip(w)?,
            }
        }
        Ok(Block {
            strings: Strings(strings),
            granularity,
            lat_offset,
            lon_offset,
            groups,
        })
    }

    /// An object's tags as strings, from its indexes ([`Way::tags`],
    /// [`Relation::tags`], a node's [`NodeTags`]); an index past the
    /// block's table or a string that isn't UTF-8 is an error.
    pub fn tags(&self, tags: impl Iterator<Item = Result<(u64, u64)>>) -> impl Iterator<Item = Result<(&'a str, &'a str)>> {
        let strings = &self.strings;
        tags.map(move |t| {
            let (k, v) = t?;
            Ok((strings.get(k)?, strings.get(v)?))
        })
    }

    /// The first and last kinds, and whether they never fall back.
    pub fn kinds(&self) -> Result<Option<(Ty, Ty, bool)>> {
        let mut first = None;
        let mut last: Option<Ty> = None;
        let mut rising = true;
        for g in &self.groups {
            let Some(t) = group_kind(g)? else { continue };
            if last.is_some_and(|l| t < l) {
                rising = false;
            }
            first.get_or_insert(t);
            last = Some(t);
        }
        Ok(first.zip(last).map(|(f, l)| (f, l, rising)))
    }

    /// osmium's (and osmpbf's) decimicrodegrees: (offset + granularity *
    /// value) / 100, truncated.
    #[inline]
    fn coord(offset: i64, granularity: i64, raw: i64) -> Result<i32> {
        let scaled = granularity.checked_mul(raw).context("node coordinate overflows i64")?;
        let nano = offset.checked_add(scaled).context("node coordinate overflows i64")?;
        i32::try_from(nano / 100).context("node coordinate overflows i32")
    }
    #[inline]
    fn lon(&self, raw: i64) -> Result<i32> {
        let v = Self::coord(self.lon_offset, self.granularity, raw)?;
        ensure!(
            (-crate::nodes::MAX_LON..=crate::nodes::MAX_LON).contains(&v),
            "node longitude {v} out of WGS84 range"
        );
        Ok(v)
    }
    #[inline]
    fn lat(&self, raw: i64) -> Result<i32> {
        let v = Self::coord(self.lat_offset, self.granularity, raw)?;
        ensure!(
            (-crate::nodes::MAX_LAT..=crate::nodes::MAX_LAT).contains(&v),
            "node latitude {v} out of WGS84 range"
        );
        Ok(v)
    }

    /// Each node: id, lon, lat (1e-7 degrees) and its tags.
    pub fn nodes(&self, mut f: impl FnMut(i64, i32, i32, NodeTags<'a>) -> Result<()>) -> Result<()> {
        for g in &self.groups {
            let mut p = Pb::new(g);
            while let Some((field, w)) = p.key()? {
                match (field, w) {
                    (1, 2) => {
                        let mut n = Pb::new(p.bytes()?);
                        let (mut id, mut lat, mut lon) = (0i64, 0i64, 0i64);
                        let (mut keys, mut vals) = (Packed::default(), Packed::default());
                        while let Some((f2, w2)) = n.key()? {
                            match (f2, w2) {
                                (1, 0) => id = n.zigzag()?,
                                (2, 2) => keys = Packed::of(n.bytes()?),
                                (3, 2) => vals = Packed::of(n.bytes()?),
                                (8, 0) => lat = n.zigzag()?,
                                (9, 0) => lon = n.zigzag()?,
                                _ => n.skip(w2)?,
                            }
                        }
                        f(id, self.lon(lon)?, self.lat(lat)?, NodeTags::Plain(TagIdx { keys, vals }))?;
                    }
                    (2, 2) => {
                        let mut d = Pb::new(p.bytes()?);
                        let (mut ids, mut lats, mut lons, mut kv) = (Packed::default(), Packed::default(), Packed::default(), Packed::default());
                        while let Some((f2, w2)) = d.key()? {
                            match (f2, w2) {
                                (1, 2) => ids = Packed::of(d.bytes()?),
                                (8, 2) => lats = Packed::of(d.bytes()?),
                                (9, 2) => lons = Packed::of(d.bytes()?),
                                (10, 2) => kv = Packed::of(d.bytes()?),
                                _ => d.skip(w2)?,
                            }
                        }
                        let has_tags = !kv.is_empty();
                        let (mut id, mut lat, mut lon) = (0i64, 0i64, 0i64);
                        while let Some(di) = ids.next_sint()? {
                            let (Some(dlat), Some(dlon)) = (lats.next_sint()?, lons.next_sint()?) else {
                                bail!("dense nodes' lists differ in length");
                            };
                            id = id.checked_add(di).context("dense node id overflows i64")?;
                            lat = lat.checked_add(dlat).context("dense node lat overflows i64")?;
                            lon = lon.checked_add(dlon).context("dense node lon overflows i64")?;
                            f(id, self.lon(lon)?, self.lat(lat)?, NodeTags::Dense(DenseTags { kv }))?;
                            if has_tags {
                                // Past this node's tags, whether or not f read
                                // them: each node's ends with its 0.
                                loop {
                                    match kv.next_u64()? {
                                        Some(0) => break,
                                        None => bail!("a dense node's tags end without their 0"),
                                        Some(_) => {
                                            if kv.next_u64()?.is_none() {
                                                bail!("a dense node's tag key without a value");
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if lats.next_sint()?.is_some() || lons.next_sint()?.is_some() {
                            bail!("dense nodes' lists differ in length");
                        }
                        // Tags for every node or for none: nothing may follow
                        // the last node's 0.
                        if !kv.is_empty() {
                            bail!("dense nodes' tags run past their last node");
                        }
                    }
                    _ => p.skip(w)?,
                }
            }
        }
        Ok(())
    }

    pub fn ways(&self, mut f: impl FnMut(Way<'a>) -> Result<()>) -> Result<()> {
        for g in &self.groups {
            let mut p = Pb::new(g);
            while let Some((field, w)) = p.key()? {
                if (field, w) != (3, 2) {
                    p.skip(w)?;
                    continue;
                }
                let mut m = Pb::new(p.bytes()?);
                let mut way = Way {
                    id: 0,
                    tags: TagIdx::default(),
                    refs: Packed::default(),
                };
                while let Some((f2, w2)) = m.key()? {
                    match (f2, w2) {
                        (1, 0) => way.id = m.varint()? as i64,
                        (2, 2) => way.tags.keys = Packed::of(m.bytes()?),
                        (3, 2) => way.tags.vals = Packed::of(m.bytes()?),
                        (8, 2) => way.refs = Packed::of(m.bytes()?),
                        _ => m.skip(w2)?,
                    }
                }
                f(way)?;
            }
        }
        Ok(())
    }

    pub fn relations(&self, mut f: impl FnMut(Relation<'a>) -> Result<()>) -> Result<()> {
        for g in &self.groups {
            let mut p = Pb::new(g);
            while let Some((field, w)) = p.key()? {
                if (field, w) != (4, 2) {
                    p.skip(w)?;
                    continue;
                }
                let mut m = Pb::new(p.bytes()?);
                let mut r = Relation {
                    id: 0,
                    tags: TagIdx::default(),
                    roles: Packed::default(),
                    memids: Packed::default(),
                    types: Packed::default(),
                };
                while let Some((f2, w2)) = m.key()? {
                    match (f2, w2) {
                        (1, 0) => r.id = m.varint()? as i64,
                        (2, 2) => r.tags.keys = Packed::of(m.bytes()?),
                        (3, 2) => r.tags.vals = Packed::of(m.bytes()?),
                        (8, 2) => r.roles = Packed::of(m.bytes()?),
                        (9, 2) => r.memids = Packed::of(m.bytes()?),
                        (10, 2) => r.types = Packed::of(m.bytes()?),
                        _ => m.skip(w2)?,
                    }
                }
                f(r)?;
            }
        }
        Ok(())
    }
}

/// A way's node refs, delta decoded; a varint cut short is an error.
pub fn refs(mut p: Packed<'_>) -> Result<Vec<i64>> {
    let mut out = Vec::new();
    let mut id = 0i64;
    while let Some(d) = p.next_sint()? {
        id = id.checked_add(d).context("way node ref overflows i64")?;
        out.push(id);
    }
    Ok(out)
}

pub struct Pbf {
    file: File,
    /// Each OSMData blob: where its Blob message starts, and its length.
    blobs: Vec<(u64, u32)>,
    /// The OSMHeader's required features (checked: all are ones read here).
    pub required_features: Vec<String>,
    /// The OSMHeader's replication timestamp, in seconds since 1970, when
    /// it has one (Geofabrik's extracts do).
    pub replication_timestamp: Option<i64>,
}

impl std::fmt::Debug for Pbf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pbf")
            .field("blobs", &self.blobs.len())
            .field("required_features", &self.required_features)
            .field("replication_timestamp", &self.replication_timestamp)
            .finish_non_exhaustive()
    }
}

/// The required features an extract can be read under, as osmium reads
/// them. HistoricalInformation (a history file, an object in many versions)
/// osmium reads too, but this reader gives one version of each object, so
/// it's refused.
const FEATURES: [&str; 3] = ["OsmSchema-V0.6", "DenseNodes", "LocationsOnWays"];

/// The most a block may inflate to: OSM's PBF limit, and osmium's.
const MAX_BLOCK: usize = 32 << 20;

/// A Blob message's data, inflated into `out` when it's zlib.
fn unpack<'b>(raw: &'b [u8], out: &'b mut Vec<u8>, what: &str) -> Result<&'b [u8]> {
    let mut p = Pb::new(raw);
    let (mut plain, mut zlib, mut raw_size): (Option<&[u8]>, Option<&[u8]>, Option<usize>) = (None, None, None);
    while let Some((f, w)) = p.key()? {
        match (f, w) {
            (1, 2) => plain = Some(p.bytes()?),
            (2, 0) => raw_size = Some(usize::try_from(p.varint()?).with_context(|| format!("{what}: raw size overflows usize"))?),
            (3, 2) => zlib = Some(p.bytes()?),
            (4 | 6 | 7, 2) => bail!("{what} uses a compression other than zlib"),
            _ => p.skip(w)?,
        }
    }
    if let Some(z) = zlib {
        let want = raw_size.with_context(|| format!("{what}: zlib data without its raw size"))?;
        if want > MAX_BLOCK {
            bail!("{what}: a block bigger than OSM's 32 MiB ({want} bytes)");
        }
        // Inflated into exactly want + 1 bytes, never more: a block that
        // says it's small and inflates past that stops there, an error,
        // before it can take any more memory.
        out.clear();
        out.resize(want + 1, 0);
        let mut d = flate2::Decompress::new(true);
        loop {
            let (in0, out0) = (d.total_in(), d.total_out());
            let status = d.decompress(&z[in0 as usize..], &mut out[out0 as usize..], flate2::FlushDecompress::Finish)?;
            if d.total_out() as usize > want {
                bail!("{what}: inflates past its declared {want} bytes");
            }
            if status == flate2::Status::StreamEnd {
                break;
            }
            if d.total_in() == in0 && d.total_out() == out0 {
                bail!("{what}: zlib data ends early");
            }
        }
        let n = d.total_out() as usize;
        out.truncate(n);
        if n != want {
            bail!("{what}: {n} bytes inflated, {want} promised");
        }
        return Ok(out);
    }
    plain.with_context(|| format!("{what} has no data"))
}

/// The blocks that may hold each kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ranges {
    pub nodes: Range<usize>,
    pub ways: Range<usize>,
    pub relations: Range<usize>,
}

impl Ranges {
    /// Checks that every one of `n` blocks is in some kind's range, so a
    /// reader that reads each kind's range reads every block.
    pub fn cover(&self, n: usize) -> Result<()> {
        if let Some(i) = (0..n).find(|i| !self.nodes.contains(i) && !self.ways.contains(i) && !self.relations.contains(i)) {
            bail!("block {i} is in no kind's blocks; the extract isn't sorted (nodes, ways, relations; osmium sort would fix it)");
        }
        Ok(())
    }

    /// Checks that block `i` holds only kinds whose range it's in, so a
    /// reader of each kind's range misses nothing in it. Read as each pass
    /// unpacks its blocks: with `cover`, an extract out of order is an
    /// error, never a pass that quietly finds nothing.
    pub fn holds(&self, i: usize, block: &Block) -> Result<()> {
        let Some((first, last, rising)) = block.kinds()? else { return Ok(()) };
        let range = |t: Ty| match t {
            Ty::Node => &self.nodes,
            Ty::Way => &self.ways,
            Ty::Relation => &self.relations,
        };
        let kinds = [Ty::Node, Ty::Way, Ty::Relation];
        let held = kinds.iter().filter(|&&t| if rising { first <= t && t <= last } else { true });
        if let Some(t) = held.into_iter().find(|&&t| !range(t).contains(&i)) {
            bail!("block {i} holds {t:?}s outside their blocks; the extract isn't sorted (nodes, ways, relations; osmium sort would fix it)");
        }
        Ok(())
    }
}

thread_local! {
    static BUFFERS: RefCell<(Vec<u8>, Vec<u8>)> = const { RefCell::new((Vec::new(), Vec::new())) };
}

impl Pbf {
    /// Finds every blob by reading the file once, front to back (which
    /// also brings it into the page cache for the passes).
    pub fn open(path: &Path) -> Result<Pbf> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let len = file.metadata()?.len();
        let mut blobs = Vec::new();
        let mut required_features: Option<Vec<String>> = None;
        let mut replication_timestamp = None;
        let mut at = 0u64;
        {
            let mut r = BufReader::with_capacity(8 << 20, &file);
            while at < len {
                let mut size = [0u8; 4];
                r.read_exact(&mut size)?;
                let hlen = u32::from_be_bytes(size) as usize;
                if hlen > 64 * 1024 {
                    bail!("a blob header too big at byte {at}");
                }
                let mut header = vec![0u8; hlen];
                r.read_exact(&mut header)?;
                let mut p = Pb::new(&header);
                let (mut kind, mut datasize): (&[u8], u64) = (b"", 0);
                while let Some((f, w)) = p.key()? {
                    match (f, w) {
                        (1, 2) => kind = p.bytes()?,
                        (3, 0) => datasize = p.varint()?,
                        _ => p.skip(w)?,
                    }
                }
                let data_at = at + 4 + hlen as u64;
                if datasize > 64 << 20 || data_at + datasize > len {
                    bail!("a blob past the end of the file at byte {at}");
                }
                match (kind, &required_features) {
                    (b"OSMHeader", None) => {
                        let mut raw = vec![0u8; datasize as usize];
                        r.read_exact(&mut raw)?;
                        let mut out = Vec::new();
                        let data = unpack(&raw, &mut out, "the OSMHeader block")?;
                        let mut p = Pb::new(data);
                        let mut features = Vec::new();
                        while let Some((f, w)) = p.key()? {
                            match (f, w) {
                                (4, 2) => features.push(std::str::from_utf8(p.bytes()?).context("a required feature that isn't UTF-8")?.to_string()),
                                (32, 0) => replication_timestamp = Some(p.varint()? as i64),
                                _ => p.skip(w)?,
                            }
                        }
                        if let Some(f) = features.iter().find(|f| !FEATURES.contains(&f.as_str())) {
                            bail!("the extract needs a feature this builder doesn't read: {f}");
                        }
                        required_features = Some(features);
                        at = data_at + datasize;
                        continue;
                    }
                    (b"OSMHeader", Some(_)) => bail!("a second OSMHeader block at byte {at}"),
                    (b"OSMData", Some(_)) => blobs.push((data_at, datasize as u32)),
                    (b"OSMData", None) => bail!("the extract doesn't start with an OSMHeader block"),
                    _ => bail!("an unknown blob type at byte {at}"),
                }
                r.seek_relative(datasize as i64)?;
                at = data_at + datasize;
            }
        }
        let Some(required_features) = required_features else {
            bail!("{} has no OSMHeader block (an empty or truncated extract)", path.display());
        };
        Ok(Pbf {
            file,
            blobs,
            required_features,
            replication_timestamp,
        })
    }

    pub fn len(&self) -> usize {
        self.blobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blobs.is_empty()
    }

    /// Block `i`, read and unpacked into this thread's buffers.
    pub fn with_block<T>(&self, i: usize, f: impl FnOnce(&Block) -> Result<T>) -> Result<T> {
        let &(at, size) = self.blobs.get(i).ok_or_else(|| anyhow::anyhow!("block index {i} out of bounds"))?;
        BUFFERS.with(|cell| {
            let mut bufs = cell.borrow_mut();
            let (raw, out) = &mut *bufs;
            raw.resize(size as usize, 0);
            self.file.read_exact_at(raw, at).with_context(|| format!("reading block {i}"))?;
            let data = unpack(raw, out, &format!("block {i}"))?;
            let block = Block::parse(data).with_context(|| format!("parsing block {i}"))?;
            f(&block)
        })
    }

    fn kinds(&self, i: usize) -> Result<Option<(Ty, Ty)>> {
        self.with_block(i, |b| Ok(b.kinds()?.map(|(f, l, _)| (f, l))))
    }

    /// Where each kind's blocks are. Falls back to every block for every
    /// pass if a block is empty (the search needs each to have a kind).
    pub fn ranges(&self) -> Result<Ranges> {
        let n = self.len();
        let all = Ranges {
            nodes: 0..n,
            ways: 0..n,
            relations: 0..n,
        };
        let mut kinds: Vec<Option<Option<(Ty, Ty)>>> = vec![None; n];
        let mut search = |pred: &dyn Fn(Ty, Ty) -> bool| -> Result<Option<usize>> {
            let (mut lo, mut hi) = (0usize, n);
            while lo < hi {
                let mid = (lo + hi) / 2;
                let cached = match kinds[mid] {
                    Some(k) => k,
                    None => {
                        let k = self.kinds(mid)?;
                        kinds[mid] = Some(k);
                        k
                    }
                };
                let Some((f, l)) = cached else { return Ok(None) };
                if pred(f, l) {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            Ok(Some(lo))
        };
        let (Some(way_start), Some(rel_start), Some(node_end), Some(way_end)) = (
            search(&|_, l| l >= Ty::Way)?,
            search(&|_, l| l >= Ty::Relation)?,
            search(&|f, _| f >= Ty::Way)?,
            search(&|f, _| f >= Ty::Relation)?,
        ) else {
            return Ok(all);
        };
        Ok(Ranges {
            nodes: 0..node_end,
            ways: way_start..way_end.max(way_start),
            relations: rel_start..n,
        })
    }

    /// `f` on each block of `range`, on every core, results in order.
    pub fn each<T: Send>(&self, range: Range<usize>, f: impl Fn(usize, &Block) -> Result<T> + Sync) -> Result<Vec<T>> {
        range.into_par_iter().map(|i| self.with_block(i, |b| f(i, b))).collect()
    }
}

/// Checks that ids rise through a pass, block by block: (first, last) of
/// each block in order, each block having checked itself.
pub fn check_order(spans: &[Option<(i64, i64)>], what: &str) -> Result<()> {
    let mut last: Option<i64> = None;
    for s in spans.iter().flatten() {
        if let Some(l) = last
            && s.0 <= l
        {
            bail!(
                "the extract's {what} aren't sorted by id ({} after {l}); osmium export would refuse it too",
                s.0
            );
        }
        last = Some(s.1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
        out
    }

    fn field(n: u32, bytes: &[u8]) -> Vec<u8> {
        let mut out = varint((u64::from(n) << 3) | 2);
        out.extend(varint(bytes.len() as u64));
        out.extend_from_slice(bytes);
        out
    }

    fn number(n: u32, v: u64) -> Vec<u8> {
        let mut out = varint(u64::from(n) << 3);
        out.extend(varint(v));
        out
    }

    /// A temporary file, removed when dropped.
    struct Temp(std::path::PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).ok();
        }
    }

    fn temp(bytes: &[u8]) -> Temp {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "sidewinder-pbf-test-{}-{}.osm.pbf",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&p, bytes).unwrap();
        Temp(p)
    }

    /// A file of blobs, (type, data), each stored raw.
    fn file(blobs: &[(&str, Vec<u8>)]) -> Temp {
        let mut bytes = Vec::new();
        for (kind, data) in blobs {
            let blob = field(1, data);
            let mut header = field(1, kind.as_bytes());
            header.extend(number(3, blob.len() as u64));
            bytes.extend_from_slice(&(header.len() as u32).to_be_bytes());
            bytes.extend(header);
            bytes.extend(blob);
        }
        temp(&bytes)
    }

    fn header(features: &[&str]) -> Vec<u8> {
        features.iter().flat_map(|f| field(4, f.as_bytes())).collect()
    }

    /// One block holding one way, its refs, keys and values packed as given.
    fn way_block(refs: &[u8], keys: &[u8], vals: &[u8]) -> Vec<u8> {
        let strings: Vec<u8> = ["", "highway", "residential"].iter().flat_map(|s| field(1, s.as_bytes())).collect();
        let mut way = number(1, 1);
        way.extend(field(2, keys));
        way.extend(field(3, vals));
        way.extend(field(8, refs));
        let mut block = field(1, &strings);
        block.extend(field(2, &field(3, &way)));
        block
    }

    fn ways_refs(path: &std::path::Path) -> Result<Vec<i64>> {
        let pbf = Pbf::open(path)?;
        let out = pbf.each(0..pbf.len(), |_, b| {
            let mut all = Vec::new();
            b.ways(|w| {
                for kv in w.tags {
                    kv?;
                }
                all.extend(refs(w.refs)?);
                Ok(())
            })?;
            Ok(all)
        })?;
        Ok(out.into_iter().flatten().collect())
    }

    #[test]
    fn a_varint_cut_short_is_an_error_not_the_end() {
        let ok = file(&[
            ("OSMHeader", header(&["OsmSchema-V0.6", "DenseNodes"])),
            ("OSMData", way_block(&[2, 2, 2], &[1], &[2])),
        ]);
        assert_eq!(ways_refs(&ok.0).unwrap(), [1, 2, 3]);
        // 02 02 80: refs 1, 2, then a varint that never ends. osmium refuses
        // the block; read as the field's end it would shorten the way.
        let cut = file(&[("OSMHeader", header(&["OsmSchema-V0.6"])), ("OSMData", way_block(&[2, 2, 0x80], &[1], &[2]))]);
        assert!(ways_refs(&cut.0).is_err());
        let uneven = file(&[("OSMHeader", header(&["OsmSchema-V0.6"])), ("OSMData", way_block(&[2], &[1, 1], &[2]))]);
        assert!(ways_refs(&uneven.0).is_err(), "two keys, one value");
    }

    #[test]
    fn an_extract_needs_its_header() {
        let empty = temp(&[]);
        let e = Pbf::open(&empty.0).expect_err("an empty file is refused").to_string();
        assert!(e.contains("OSMHeader"), "{e}");
        let headless = file(&[("OSMData", way_block(&[2], &[1], &[2]))]);
        assert!(Pbf::open(&headless.0).is_err());
        let history = file(&[("OSMHeader", header(&["OsmSchema-V0.6", "HistoricalInformation"]))]);
        assert!(Pbf::open(&history.0).is_err());
        let unknown = file(&[("OSMHeader", header(&["OsmSchema-V0.6", "Sort.Spatially"]))]);
        assert!(Pbf::open(&unknown.0).is_err());
        let twice = file(&[("OSMHeader", header(&["OsmSchema-V0.6"])), ("OSMHeader", header(&["OsmSchema-V0.6"]))]);
        assert!(Pbf::open(&twice.0).is_err());
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tower-grove.osm.pbf");
        let pbf = Pbf::open(&fixture).unwrap();
        assert_eq!(pbf.required_features, ["OsmSchema-V0.6", "DenseNodes"]);
    }

    /// A block of dense nodes with ids 1, 2, ... at (0, 0), and keys_vals as given.
    fn dense_block(nodes: usize, keys_vals: &[u8]) -> Vec<u8> {
        let strings: Vec<u8> = ["", "highway", "stop"].iter().flat_map(|s| field(1, s.as_bytes())).collect();
        let mut dense = field(1, &vec![2u8; nodes]); // deltas of +1, zigzagged
        dense.extend(field(8, &vec![0u8; nodes]));
        dense.extend(field(9, &vec![0u8; nodes]));
        if !keys_vals.is_empty() {
            dense.extend(field(10, keys_vals));
        }
        let mut block = field(1, &strings);
        block.extend(field(2, &field(2, &dense)));
        block
    }

    /// Each node's id and tags, or the decoding error.
    type NodesTags = Vec<(i64, Vec<(u64, u64)>)>;

    fn dense_tags(nodes: usize, keys_vals: &[u8]) -> Result<NodesTags> {
        let f = file(&[
            ("OSMHeader", header(&["OsmSchema-V0.6", "DenseNodes"])),
            ("OSMData", dense_block(nodes, keys_vals)),
        ]);
        let pbf = Pbf::open(&f.0)?;
        let out = pbf.each(0..pbf.len(), |_, b| {
            let mut all = Vec::new();
            b.nodes(|id, _, _, tags| {
                all.push((id, tags.collect::<Result<Vec<_>>>()?));
                Ok(())
            })?;
            Ok(all)
        })?;
        Ok(out.into_iter().flatten().collect())
    }

    #[test]
    fn dense_tags_end_with_each_nodes_0_and_nothing_after() {
        // Two nodes, a tag on the first: 1 2 0, then 0.
        assert_eq!(dense_tags(2, &[1, 2, 0, 0]).unwrap(), [(1, vec![(1, 2)]), (2, vec![])]);
        // No tags in the block at all: keys_vals left out.
        assert_eq!(dense_tags(2, &[]).unwrap(), [(1, vec![]), (2, vec![])]);
        // Two nodes, no delimiters: the second's tags end early.
        assert!(dense_tags(2, &[1, 2]).is_err());
        // One node, its 0, then a varint cut short: data past the last node.
        assert!(dense_tags(1, &[0, 0x80]).is_err());
        // One node, its 0, then more tags for no node.
        assert!(dense_tags(1, &[0, 1, 2, 0]).is_err());
    }

    /// A file whose data block is zlib, declaring `raw_size`.
    fn zlib_file(data: &[u8], raw_size: u64) -> Temp {
        use std::io::Write;
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(data).unwrap();
        let z = z.finish().unwrap();
        let mut blob = number(2, raw_size);
        blob.extend(field(3, &z));
        let mut bytes = Vec::new();
        for (kind, blob) in [("OSMHeader", field(1, &header(&["OsmSchema-V0.6"]))), ("OSMData", blob)] {
            let mut h = field(1, kind.as_bytes());
            h.extend(number(3, blob.len() as u64));
            bytes.extend_from_slice(&(h.len() as u32).to_be_bytes());
            bytes.extend(h);
            bytes.extend(blob);
        }
        temp(&bytes)
    }

    fn inflate(f: &Temp) -> Result<usize> {
        let pbf = Pbf::open(&f.0)?;
        pbf.with_block(0, |b| Ok(b.groups.len()))
    }

    #[test]
    fn a_block_inflates_to_its_raw_size_and_no_further() {
        let block = way_block(&[2, 2, 2], &[1], &[2]);
        assert_eq!(inflate(&zlib_file(&block, block.len() as u64)).unwrap(), 1);
        // A bomb: 20 MB of zeros, some 20 kB compressed, saying it's 1 kB.
        // Inflation stops at 1 kB and an error, not at 20 MB.
        let bomb = zlib_file(&vec![0u8; 20 << 20], 1024);
        let e = inflate(&bomb).unwrap_err().to_string();
        assert!(e.contains("past its declared"), "{e}");
        // Short of its size, and past OSM's 32 MiB limit, are errors too.
        assert!(inflate(&zlib_file(&block, block.len() as u64 + 1)).is_err());
        assert!(inflate(&zlib_file(&block, 33 << 20)).is_err());
    }

    #[test]
    fn dense_delta_and_coordinate_overflow_returns_err() {
        let zigzag = |v: i64| -> Vec<u8> {
            let mut u = ((v << 1) ^ (v >> 63)) as u64;
            let mut out = Vec::new();
            loop {
                let mut b = (u & 0x7f) as u8;
                u >>= 7;
                if u != 0 {
                    b |= 0x80;
                }
                out.push(b);
                if u == 0 {
                    break;
                }
            }
            out
        };
        let mut ids = zigzag(i64::MAX);
        ids.extend(zigzag(1)); // i64::MAX + 1 overflows
        let mut dense = field(1, &ids);
        dense.extend(field(8, &[0, 0]));
        dense.extend(field(9, &[0, 0]));
        let mut block = field(1, &field(1, b""));
        block.extend(field(2, &field(2, &dense)));
        let f = file(&[("OSMHeader", header(&["OsmSchema-V0.6", "DenseNodes"])), ("OSMData", block)]);
        let pbf = Pbf::open(&f.0).unwrap();
        let err = pbf.with_block(0, |b| b.nodes(|_, _, _, _| Ok(())));
        assert!(err.is_err(), "i64 delta overflow must return Err");
    }

    #[test]
    fn out_of_wgs84_node_coordinates_return_err_and_boundaries_succeed() {
        let zigzag_u64 = |v: i64| -> u64 { ((v << 1) ^ (v >> 63)) as u64 };
        let run_dense = |lon: i64, lat: i64| -> Result<Vec<(i64, i32, i32)>> {
            let mut dense = field(1, &varint(zigzag_u64(1)));
            dense.extend(field(8, &varint(zigzag_u64(lat))));
            dense.extend(field(9, &varint(zigzag_u64(lon))));
            let mut block = field(1, &field(1, b""));
            block.extend(field(2, &field(2, &dense)));
            let f = file(&[("OSMHeader", header(&["OsmSchema-V0.6", "DenseNodes"])), ("OSMData", block)]);
            let pbf = Pbf::open(&f.0)?;
            pbf.with_block(0, |b| {
                let mut out = Vec::new();
                b.nodes(|id, lo, la, _| {
                    out.push((id, lo, la));
                    Ok(())
                })?;
                Ok(out)
            })
        };
        let run_plain = |lon: i64, lat: i64| -> Result<Vec<(i64, i32, i32)>> {
            let mut node = number(1, zigzag_u64(1));
            node.extend(number(8, zigzag_u64(lat)));
            node.extend(number(9, zigzag_u64(lon)));
            let mut block = field(1, &field(1, b""));
            block.extend(field(2, &field(1, &node)));
            let f = file(&[("OSMHeader", header(&["OsmSchema-V0.6"])), ("OSMData", block)]);
            let pbf = Pbf::open(&f.0)?;
            pbf.with_block(0, |b| {
                let mut out = Vec::new();
                b.nodes(|id, lo, la, _| {
                    out.push((id, lo, la));
                    Ok(())
                })?;
                Ok(out)
            })
        };

        for &(lon, lat) in &[
            (i64::from(i32::MIN), 0),
            (1_800_000_001, 0),
            (-1_800_000_001, 0),
            (0, 900_000_001),
            (0, -900_000_001),
        ] {
            assert!(run_dense(lon, lat).is_err(), "dense ({lon}, {lat}) must err");
            assert!(run_plain(lon, lat).is_err(), "plain ({lon}, {lat}) must err");
        }

        for &(lon, lat) in &[(-1_800_000_000, -900_000_000), (1_800_000_000, 900_000_000), (0, 0)] {
            assert_eq!(run_dense(lon, lat).unwrap(), vec![(1, lon as i32, lat as i32)]);
            assert_eq!(run_plain(lon, lat).unwrap(), vec![(1, lon as i32, lat as i32)]);
        }
    }

    #[test]
    fn out_of_bounds_block_index_and_unknown_relation_member_type_terminate_cleanly() {
        let f = file(&[("OSMHeader", header(&["OsmSchema-V0.6"])), ("OSMData", way_block(&[2], &[1], &[2]))]);
        let pbf = Pbf::open(&f.0).unwrap();
        let err = pbf.with_block(99, |_| Ok(())).unwrap_err().to_string();
        assert!(err.contains("out of bounds"), "{err}");

        let rel = Relation {
            id: 7,
            tags: TagIdx::default(),
            roles: Packed::of(&[0, 0]),
            memids: Packed::of(&[2, 2]),
            types: Packed::of(&[9, 1]),
        };
        let mut iter = rel.members();
        assert!(iter.next().unwrap().is_err());
        assert!(iter.next().is_none(), "iterator must stop after returning an error");

        let pb = Pb::new(&[]);
        let packed = Packed::default();
        let strings = Strings(vec![Some("a")]);
        let tags = TagIdx::default();
        let dense = DenseTags::default();
        let node_tags = NodeTags::Plain(tags);
        let block = Block {
            strings: Strings(vec![]),
            granularity: 100,
            lat_offset: 0,
            lon_offset: 0,
            groups: vec![],
        };
        let way = Way { id: 1, tags, refs: packed };
        let member = Member { kind: Ty::Way, id: 1, role: 0 };
        let ranges = pbf.ranges().unwrap();
        let summary = format!("{pb:?} {packed:?} {strings:?} {tags:?} {dense:?} {node_tags:?} {block:?} {way:?} {member:?} {rel:?} {pbf:?} {ranges:?}");
        assert!(summary.contains("Pbf"));
    }
}
