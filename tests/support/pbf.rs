//! Tiny, uncompressed OSM PBFs: exercise the real importer without an osmium dependency.
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

fn varint(mut n: u64) -> Vec<u8> {
    let mut b = Vec::new();
    while n >= 128 {
        b.push(n as u8 | 128);
        n >>= 7;
    }
    b.push(n as u8);
    b
}
fn uint(out: &mut Vec<u8>, field: u64, n: u64) {
    out.extend(varint(field << 3));
    out.extend(varint(n));
}
fn bytes(out: &mut Vec<u8>, field: u64, b: &[u8]) {
    out.extend(varint(field << 3 | 2));
    out.extend(varint(b.len() as u64));
    out.extend(b);
}
fn zig(n: i64) -> u64 {
    ((n << 1) ^ (n >> 63)) as u64
}

#[derive(Default)]
pub struct Pbf {
    strings: Vec<String>,
    nodes: Vec<u8>,
    ways: Vec<u8>,
    relations: Vec<u8>,
}
impl Pbf {
    fn string(&mut self, s: &str) -> u64 {
        if self.strings.is_empty() {
            self.strings.push(String::new());
        }
        if let Some(i) = self.strings.iter().position(|v| v == s) {
            return i as u64;
        }
        self.strings.push(s.into());
        (self.strings.len() - 1) as u64
    }
    fn tags(&mut self, out: &mut Vec<u8>, tags: &[(&str, &str)]) {
        let mut keys = Vec::new();
        let mut vals = Vec::new();
        for &(k, v) in tags {
            keys.extend(varint(self.string(k)));
            vals.extend(varint(self.string(v)));
        }
        bytes(out, 2, &keys);
        bytes(out, 3, &vals);
    }
    pub fn node(&mut self, id: i64, x: f64, y: f64, tags: &[(&str, &str)]) {
        let mut b = Vec::new();
        uint(&mut b, 1, zig(id));
        self.tags(&mut b, tags);
        uint(&mut b, 8, zig((y * 1e7).round() as i64));
        uint(&mut b, 9, zig((x * 1e7).round() as i64));
        bytes(&mut self.nodes, 1, &b);
    }
    pub fn way(&mut self, id: i64, nodes: &[i64], tags: &[(&str, &str)]) {
        let mut b = Vec::new();
        uint(&mut b, 1, id as u64);
        self.tags(&mut b, tags);
        let mut refs = Vec::new();
        let mut last = 0;
        for &id in nodes {
            refs.extend(varint(zig(id - last)));
            last = id;
        }
        bytes(&mut b, 8, &refs);
        bytes(&mut self.ways, 3, &b);
    }
    #[allow(dead_code)]
    pub fn bike_relation(&mut self, id: i64, way: i64) {
        let mut b = Vec::new();
        uint(&mut b, 1, id as u64);
        self.tags(&mut b, &[("type", "route"), ("route", "bicycle"), ("network", "lcn")]);
        bytes(&mut b, 8, &[0]);
        bytes(&mut b, 9, &varint(zig(way)));
        bytes(&mut b, 10, &[1]);
        bytes(&mut self.relations, 4, &b);
    }
    #[allow(dead_code)]
    pub fn relation(&mut self, id: i64, members: &[(u64, i64, &str)], tags: &[(&str, &str)]) {
        let mut b = Vec::new();
        uint(&mut b, 1, id as u64);
        self.tags(&mut b, tags);
        let (mut roles, mut refs, mut types) = (Vec::new(), Vec::new(), Vec::new());
        let mut last = 0;
        for &(kind, member, role) in members {
            roles.extend(varint(self.string(role)));
            refs.extend(varint(zig(member - last)));
            types.extend(varint(kind));
            last = member;
        }
        bytes(&mut b, 8, &roles);
        bytes(&mut b, 9, &refs);
        bytes(&mut b, 10, &types);
        bytes(&mut self.relations, 4, &b);
    }
    pub fn blocks(&self) -> Vec<Vec<u8>> {
        [&self.nodes, &self.ways, &self.relations]
            .into_iter()
            .map(|group| {
                let mut table = Vec::new();
                for s in &self.strings {
                    bytes(&mut table, 1, s.as_bytes());
                }
                let mut block = Vec::new();
                bytes(&mut block, 1, &table);
                bytes(&mut block, 2, group);
                block
            })
            .collect()
    }
}
pub struct File(pub PathBuf);
impl File {
    pub fn new(blocks: &[Vec<u8>]) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!("sidewinder-pbf-{}-{}.osm.pbf", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let mut file = Vec::new();
        // An extract starts with its OSMHeader block, naming what a reader needs.
        let mut head = Vec::new();
        bytes(&mut head, 4, b"OsmSchema-V0.6");
        for (kind, block) in std::iter::once((&b"OSMHeader"[..], &head)).chain(blocks.iter().map(|b| (&b"OSMData"[..], b))) {
            let mut blob = Vec::new();
            bytes(&mut blob, 1, block);
            let mut header = Vec::new();
            bytes(&mut header, 1, kind);
            uint(&mut header, 3, blob.len() as u64);
            file.extend((header.len() as u32).to_be_bytes());
            file.extend(header);
            file.extend(blob);
        }
        std::fs::write(&path, file).unwrap();
        Self(path)
    }
}
impl Drop for File {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).unwrap();
    }
}
