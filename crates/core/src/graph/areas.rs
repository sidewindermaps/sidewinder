//! Graph areas sidecars (`.swmap.areas`): busy streets, parks, vibrance, sights, and path names.

use super::Graph;
use super::load::DEEP_VERIFY_EDGE_LIMIT;
use super::sections::{MAGIC, MAGIC_V5};
use crate::sections::{self, MappedSections};
use crate::sha256;
use anyhow::{Context, Result, ensure};
use bytemuck::{Pod, Zeroable};
use std::path::Path;
use std::sync::{Arc, OnceLock};

/// What an unnamed path is to the streets around it: the street it runs beside
/// and for how far, and the street it crosses. Name ids are 0 for none.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug)]
pub struct PathName {
    pub edge: u32,
    pub beside: u32,
    /// Decimetres of the stretch beside that street.
    pub beside_dm: u32,
    pub crosses: u32,
}

/// On a busy street, or beside one (its sidewalk).
pub const AREA_BUSY: u8 = 1;
/// In a park, garden, cemetery or nature reserve.
pub const AREA_PARK: u8 = 2;
/// On a vibrant block: shops, cafés, restaurants and the like.
pub const AREA_VIBRANT: u8 = 4;
/// Bit 6: on a vibrant block as Explore counts them (from independent places
/// when supplied, otherwise the extract's count).
pub const AREA_VIBRANT_EXPLORE: u8 = 64;
/// Bits 3-5: the best sight within `SIGHT_REACH_M` of the stretch, graded
/// 1 (detourScore 4) to 7 (10); 0 for none.
pub const AREA_SIGHT_SHIFT: u8 = 3;
pub const AREA_SIGHT: u8 = 0b0011_1000;
/// The highest sight grade.
pub const SIGHT_GRADES: u8 = 7;
/// A stretch this close to a sight passes it.
pub const SIGHT_REACH_M: f64 = 40.0;
/// The least detourScore a sight needs to be in the areas file.
pub const SIGHT_MIN_SCORE: f32 = 4.0;
/// v4 areas sidecar magic (`.swmap.areas`).
pub const AREAS_MAGIC: &[u8; 8] = b"SWAREA04";
/// v4 areas sidecar format version.
pub const AREAS_FORMAT: u32 = 4;

/// The vibrance count's code in the areas file, a byte a stretch:
/// `round(VIBRANCE_CODE_SCALE * log2(1 + count))`, 0 for none, saturating
/// at 255 (a count of about 250). Steps of about 2% of the count.
pub const VIBRANCE_CODE_SCALE: f64 = 32.0;

/// A vibrance count (vibrant places in a stretch's 3x3 neighbourhood of
/// 100 m cells, smoothed: `map_areas::vibrance`) as its byte.
pub fn vibrance_code(count: f64) -> u8 {
    if count.is_nan() || count <= 0.0 {
        return 0;
    }
    (VIBRANCE_CODE_SCALE * (1.0 + count).log2()).round().min(255.0) as u8
}

/// The count a vibrance byte stands for.
pub fn vibrance_count(code: u8) -> f64 {
    (f64::from(code) / VIBRANCE_CODE_SCALE).exp2() - 1.0
}

/// A stretch's sight grade (0 for none).
#[inline]
pub fn sight_grade(area: u8) -> u8 {
    (area & AREA_SIGHT) >> AREA_SIGHT_SHIFT
}

/// The grade a detourScore gets: 4 is 1, each point more one more, 10 is 7.
pub fn grade_of_score(score: f32) -> u8 {
    if score.is_nan() || score < SIGHT_MIN_SCORE {
        return 0;
    }
    ((score - SIGHT_MIN_SCORE).floor() as u8).saturating_add(1).min(SIGHT_GRADES)
}

/// A sight in the areas file: 12 bytes.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug, PartialEq)]
pub struct Sight {
    /// Degrees times 1e7, as the graph's points.
    pub lon: i32,
    pub lat: i32,
    /// detourScore times 10 (40-100).
    pub score10: u8,
    /// `SIGHT_KINDS`' index, 0 for another.
    pub kind: u8,
    pub _pad: [u8; 2],
}

/// The places' sight kinds, by their index in `Sight::kind`. Append only.
pub const SIGHT_KINDS: [&str; 7] = ["other", "art", "history", "nature", "view", "water", "odd"];

impl Sight {
    pub fn new(lon: f64, lat: f64, score: f32, kind: &str) -> Sight {
        Sight {
            lon: (lon * 1e7).round() as i32,
            lat: (lat * 1e7).round() as i32,
            score10: (score * 10.0).round().clamp(0.0, 255.0) as u8,
            kind: SIGHT_KINDS.iter().position(|k| *k == kind).unwrap_or(0) as u8,
            _pad: [0; 2],
        }
    }

    pub fn score(&self) -> f32 {
        f32::from(self.score10) / 10.0
    }

    pub fn kind_name(&self) -> &'static str {
        SIGHT_KINDS.get(self.kind as usize).copied().unwrap_or("other")
    }
}

/// The file beside a graph that holds its stretches' graph areas (`.swmap.areas`).
pub fn areas_path(graph: &Path) -> std::path::PathBuf {
    let mut p = graph.as_os_str().to_owned();
    p.push(".areas");
    std::path::PathBuf::from(p)
}

/// Reads the 16-byte `graph_id` content digest from a v4 or v5 `.swmap` file
/// without keeping the mapping alive.
pub fn read_graph_id(graph: &Path) -> Result<[u8; 16]> {
    let (secs, _) = MappedSections::open_any(graph, &[MAGIC, MAGIC_V5])?;
    let bytes = secs.get("graph_id").with_context(|| format!("{} has no graph_id", graph.display()))?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("{}: invalid graph_id length ({})", graph.display(), bytes.len()))
}

/// Writes a graph's areas and its paths' streets beside it, stamped with the
/// graph's `graph_id`.
pub fn save_areas(graph: &Path, flags: &[u8], names: &[PathName], meta: &serde_json::Value) -> Result<u64> {
    save_areas_with_parks(graph, flags, names, meta, &[])
}

pub fn save_areas_with_parks(graph: &Path, flags: &[u8], names: &[PathName], meta: &serde_json::Value, parks: &[crate::parks::Park]) -> Result<u64> {
    save_areas_with_sights(graph, flags, names, meta, parks, &[])
}

/// Flags with sight grades, path names, parks and sights, without vibrance.
pub fn save_areas_with_sights(
    graph: &Path,
    flags: &[u8],
    names: &[PathName],
    meta: &serde_json::Value,
    parks: &[crate::parks::Park],
    sights: &[Sight],
) -> Result<u64> {
    save_areas_with_vibrance(graph, flags, names, meta, parks, sights, &[])
}

/// The whole v4 areas file: flags with sight grades, path names, parks, sights,
/// optional vibrance bytes, and the graph's 16-byte `graph_id`.
pub fn save_areas_with_vibrance(
    graph: &Path,
    flags: &[u8],
    names: &[PathName],
    meta: &serde_json::Value,
    parks: &[crate::parks::Park],
    sights: &[Sight],
    vibrance: &[u8],
) -> Result<u64> {
    let graph_id = read_graph_id(graph)?;
    save_areas_for(
        &areas_path(graph),
        graph_id,
        AreasPayload {
            flags,
            names,
            meta,
            parks,
            sights,
            vibrance,
        },
    )
}

/// Sections carried by an areas sidecar (`.swmap.areas`).
#[derive(Clone, Copy)]
pub struct AreasPayload<'a> {
    pub flags: &'a [u8],
    pub names: &'a [PathName],
    pub meta: &'a serde_json::Value,
    pub parks: &'a [crate::parks::Park],
    pub sights: &'a [Sight],
    pub vibrance: &'a [u8],
}

/// Writes an areas file at `out` stamped with an explicit `graph_id`.
pub fn save_areas_for(out: &Path, graph_id: [u8; 16], payload: AreasPayload<'_>) -> Result<u64> {
    let parks = serde_json::to_vec(payload.parks)?;
    let mut meta = payload.meta.clone();
    if !meta.is_object() {
        meta = serde_json::json!({});
    }
    if let Some(m) = meta.as_object_mut() {
        m.insert("format".into(), AREAS_FORMAT.into());
        m.insert("graph_id".into(), sha256::hex(&graph_id).into());
    }
    let meta = serde_json::to_vec(&meta)?;
    let secs: [(&str, &[u8]); 7] = [
        ("graph_id", &graph_id),
        ("edge_area", payload.flags),
        ("path_names", bytemuck::cast_slice(payload.names)),
        ("meta", &meta),
        ("parks", &parks),
        ("sights", bytemuck::cast_slice(payload.sights)),
        ("vibrance", payload.vibrance),
    ];
    sections::write_atomic(out, AREAS_MAGIC, &secs)
}

/// Validates `.areas` sidecar invariants before leaking its mapping.
pub(super) fn validate_areas_sections(secs: &MappedSections, side: &Path, graph_id: &[u8; 16], n_edges: usize, n_str: usize, force_deep: bool) -> Result<()> {
    let id_bytes = secs.get("graph_id").with_context(|| format!("{} has no graph_id", side.display()))?;
    let areas_id: [u8; 16] = id_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("{}: invalid graph_id length ({})", side.display(), id_bytes.len()))?;
    ensure!(
        &areas_id == graph_id,
        "{}: areas graph_id ({}) does not match graph ({}); run `sidewinder areas` again",
        side.display(),
        sha256::hex(&areas_id),
        sha256::hex(graph_id)
    );
    let meta: serde_json::Value = serde_json::from_slice(secs.get("meta").context("areas has no meta")?).context("reading areas meta")?;
    ensure!(
        meta["format"].as_u64() == Some(u64::from(AREAS_FORMAT)),
        "{}: areas format {} isn't {AREAS_FORMAT}",
        side.display(),
        meta["format"]
    );
    if let Some(hex_id) = meta["graph_id"].as_str() {
        ensure!(hex_id == sha256::hex(graph_id), "{}: meta graph_id disagrees with graph", side.display());
    }
    let flags = secs.get("edge_area").context("areas has no edge_area")?;
    ensure!(
        flags.len() == n_edges,
        "{}: edge_area length {} does not match {} stretches",
        side.display(),
        flags.len(),
        n_edges
    );
    if let Some(bytes) = secs.get("path_names")
        && !bytes.is_empty()
    {
        let names: &[PathName] = bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("path_names: {e:?}"))?;
        if force_deep || n_edges <= DEEP_VERIFY_EDGE_LIMIT {
            for (i, p) in names.iter().enumerate() {
                ensure!((p.edge as usize) < n_edges, "path_names[{i}].edge {} out of range ({n_edges})", p.edge);
                ensure!(
                    (p.beside as usize) < n_str && (p.crosses as usize) < n_str,
                    "path_names[{i}] string id out of range ({n_str})"
                );
                if i > 0 {
                    ensure!(names[i - 1].edge < p.edge, "path_names not strictly sorted at {i}");
                }
            }
        }
    }
    if let Some(bytes) = secs.get("sights")
        && !bytes.is_empty()
    {
        let _: &[Sight] = bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("sights: {e:?}"))?;
    }
    Ok(())
}

/// Copies an `.areas` sidecar from a v4 graph to its upgraded v5 graph,
/// validating against `src_graph_id` and re-stamping with `dst_graph_id`.
/// Valid because v4 -> v5 upgrade preserves stretch and string numbering identically.
///
/// Writes to a unique sibling temp file, unmaps `src_areas`, and atomically
/// renames into `dst_areas` so same-inode replacement is safe.
pub fn restamp_areas(src_areas: &Path, src_graph_id: &[u8; 16], dst_areas: &Path, dst_graph_id: [u8; 16], n_edges: usize, n_str: usize) -> Result<u64> {
    let secs = MappedSections::open(src_areas, AREAS_MAGIC)?;
    validate_areas_sections(&secs, src_areas, src_graph_id, n_edges, n_str, true)?;
    let (staged, bytes) = {
        let mut meta: serde_json::Value = serde_json::from_slice(secs.get("meta").context("areas has no meta")?).context("reading areas meta")?;
        ensure!(meta.is_object(), "areas meta JSON must be an object");
        if let Some(m) = meta.as_object_mut() {
            m.insert("format".into(), AREAS_FORMAT.into());
            m.insert("graph_id".into(), sha256::hex(&dst_graph_id).into());
        }
        let meta_bytes = serde_json::to_vec(&meta)?;
        let out_secs: [(&str, &[u8]); 7] = [
            ("graph_id", &dst_graph_id),
            ("edge_area", secs.get("edge_area").unwrap_or(&[])),
            ("path_names", secs.get("path_names").unwrap_or(&[])),
            ("meta", &meta_bytes),
            ("parks", secs.get("parks").unwrap_or(&[])),
            ("sights", secs.get("sights").unwrap_or(&[])),
            ("vibrance", secs.get("vibrance").unwrap_or(&[])),
        ];
        sections::write_staged(dst_areas, AREAS_MAGIC, &out_secs)?
    };
    drop(secs);
    staged.commit(dst_areas)?;
    Ok(bytes)
}

impl Graph {
    /// Validates and attaches an `.areas` sidecar to this graph, checking exact
    /// `graph_id` match and every section invariant before keeping the mapping.
    pub fn try_load_areas(&mut self, side: &Path) -> Result<()> {
        self.try_load_areas_with_verify(side, true)
    }

    pub(super) fn try_load_areas_with_verify(&mut self, side: &Path, deep: bool) -> Result<()> {
        let secs = MappedSections::open(side, AREAS_MAGIC)?;
        let n_str = self.str_offsets.len().saturating_sub(1);
        validate_areas_sections(&secs, side, &self.graph_id, self.n_edges(), n_str, deep)?;
        let parks = match secs.get("parks") {
            Some(bytes) if !bytes.is_empty() => {
                let parsed: Vec<crate::parks::Park> = serde_json::from_slice(bytes).context("reading areas parks")?;
                if parsed.is_empty() {
                    None
                } else {
                    Some(Arc::new(crate::parks::Parks::try_new(parsed).context("invalid areas parks")?))
                }
            }
            _ => None,
        };
        // Every check passed; promote the areas mapping once.
        let leaked = secs.into_leaked();
        self.edge_area = leaked["edge_area"];
        self.edge_area_hash_cache = OnceLock::new();
        self.path_names = leaked.get("path_names").filter(|b| !b.is_empty()).map_or(&[][..], |b| bytemuck::cast_slice(b));
        self.sights = leaked.get("sights").filter(|b| !b.is_empty()).map_or(&[][..], |b| bytemuck::cast_slice(b));
        self.parks = parks;
        Ok(())
    }

    /// The graph areas in the file beside the graph, when there's one made for it.
    pub(super) fn with_areas(mut self, path: &Path, force_deep: bool) -> Graph {
        let side = areas_path(path);
        let deep = force_deep || self.n_edges() <= DEEP_VERIFY_EDGE_LIMIT;
        if side.exists()
            && let Err(e) = self.try_load_areas_with_verify(&side, deep)
        {
            eprintln!("{}: {e:#}", side.display());
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_areas_for_writes_explicit_graph_id_and_sections() {
        let dir = std::env::temp_dir().join(format!("sw-save-areas-for-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("region.swmap.areas");
        let graph_id = [0xAB; 16];
        let flags = [AREA_BUSY, AREA_PARK];
        let vibrance = [12, 0];
        let meta = serde_json::json!({"source": "fixture"});

        let bytes = save_areas_for(
            &out,
            graph_id,
            AreasPayload {
                flags: &flags,
                names: &[],
                meta: &meta,
                parks: &[],
                sights: &[],
                vibrance: &vibrance,
            },
        )
        .unwrap();
        assert!(bytes > 0);

        let secs = MappedSections::open(&out, AREAS_MAGIC).unwrap();
        validate_areas_sections(&secs, &out, &graph_id, 2, 1, true).unwrap();
        assert_eq!(secs.get("graph_id").unwrap(), &graph_id);
        assert_eq!(secs.get("edge_area").unwrap(), &flags);
        assert_eq!(secs.get("vibrance").unwrap(), &vibrance);
        let parsed_meta: serde_json::Value = serde_json::from_slice(secs.get("meta").unwrap()).unwrap();
        assert_eq!(parsed_meta["source"], "fixture");
        assert_eq!(parsed_meta["graph_id"], sha256::hex(&graph_id));

        drop(secs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn force_deep_validates_path_names_above_deep_verify_edge_limit() {
        let dir = std::env::temp_dir().join(format!("sw-areas-deep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("big.swmap.areas");
        let graph_id = [0xCD; 16];
        let n_edges = DEEP_VERIFY_EDGE_LIMIT + 1;
        let flags = vec![0u8; n_edges];
        // Corrupt string id `beside = 99 >= n_str (2)` inside `path_names`.
        let bad_names = [PathName {
            edge: 0,
            beside: 99,
            beside_dm: 100,
            crosses: 0,
        }];
        let meta = serde_json::json!({"source": "test"});
        save_areas_for(
            &out,
            graph_id,
            AreasPayload {
                flags: &flags,
                names: &bad_names,
                meta: &meta,
                parks: &[],
                sights: &[],
                vibrance: &[],
            },
        )
        .unwrap();

        let secs = MappedSections::open(&out, AREAS_MAGIC).unwrap();
        // Lazy check skips O(N) path_names loop above DEEP_VERIFY_EDGE_LIMIT;
        // `force_deep = true` (used by `load_verified`) must reject it.
        assert!(validate_areas_sections(&secs, &out, &graph_id, n_edges, 2, false).is_ok());
        assert!(validate_areas_sections(&secs, &out, &graph_id, n_edges, 2, true).is_err());

        drop(secs);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
