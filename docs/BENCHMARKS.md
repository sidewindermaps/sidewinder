# Benchmarks

How Sidewinder measures build speed, memory footprint, query latency, and route quality, and how to reproduce every number locally on any Geofabrik OpenStreetMap extract.

All tooling in [`bench/`](../bench/README.md) is **100% clean-room**: it uses only open OpenStreetMap extracts, public coordinates, and optional local open-source containers (GraphHopper, Valhalla, OSRM). No paid routing API caches or proprietary trip datasets are required or bundled.

## Reference Scale Measurements

Measured on release builds (`cargo build --release`) from public Geofabrik `.osm.pbf` extracts:

### Hierarchy Build & Customization (10-core Apple Silicon laptop, 24 GB RAM)

| Metric | Missouri (US state) | California (large state) | SW US (multi-state) |
|---|---:|---:|---:|
| Junctions | 2,066,438 | 6,519,155 | 10,051,169 |
| Hierarchy arcs (arcs / junction) | 7.58 M (3.67) | 28.17 M (4.32) | 42.66 M (4.24) |
| Elimination tree depth, max (mean) | 675 (282) | 1,078 (329) | 1,116 (381) |
| Nested dissection order + contraction | 9.7 s + 0.07 s | 42.8 s + 0.24 s | 74.1 s + 0.39 s |
| Query-side `.hier` footprint (`12n + 4A`) | 55 MB | 191 MB | 291 MB |
| 1 profile weights (`.hier.<hash>`, `u16`) | ~30 MB | ~112 MB | ~170 MB |
| Customize `safer` (weights + triangles) | 0.95 s | 3.7 s | 5.8 s |
| Peak RSS during hierarchy build | 1.16 GB | 2.57 GB | 3.35 GB |

Every long-trip CCH-potential search returns the exact same minimum cost (to the last `f32` bit) as unbounded Dijkstra, while keeping 330–560 km California `safer` bike legs under 450 ms.

### Continental & Transit Scale (12-thread NVMe Linux server, 64 GB RAM)

- **North America** (~20.5 GB `.osm.pbf`, ~105 M junctions): builds in ~43 min at ~32 GB peak RSS into a ~19 GB `.swmap` file. Served memory-mapped with Hilbert spatial layout; typical urban routes answer in ~20 ms median (p99 <850 ms).
- **Public transit (RAPTOR):** Full-country Netherlands GTFS (744,075 trips, 74,910 stops, 14.6 M stop times) builds in ~7 s into a 35.7 MB `.swmap.transit` file; 120 km cross-country RAPTOR searches run in ~15 ms median (~110 ms full HTTP round-trip including street access/egress routing).

## Reproducing Locally

See [`bench/README.md`](../bench/README.md) for full options:

```sh
# 1. Measure build, areas, hierarchy, warm RSS, and HTTP p50/p95/p99 latency on the bundled fixture
python3 bench/perf.py --pbf tests/fixtures/tower-grove.osm.pbf --trips bench/trips.json

# 2. Score route quality (busy-street share, bike-infra share, unlit busy crossings, turns)
python3 bench/quality.py --url http://127.0.0.1:8780 --trips bench/trips.json --mode bike --profile safer

# 3. Compare Sidewinder against local OSS GraphHopper 11.1 / Valhalla / OSRM containers
python3 bench/compare.py --sidewinder http://127.0.0.1:8780 \
  --graphhopper http://127.0.0.1:8989 \
  --valhalla http://127.0.0.1:8002 \
  --osrm http://127.0.0.1:5000 \
  --trips bench/trips.json
```

When benchmarking on your own state or country `.osm.pbf`, record your CPU model, core count, RAM, NVMe/SSD model, `sidewinder --version`, and Geofabrik extract date alongside the JSON report produced by `bench/perf.py`.
