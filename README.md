# Sidewinder

**A single-binary Rust routing engine for bikes, walks, public transit, and cars on OpenStreetMap.**

Sidewinder compiles any OpenStreetMap `.osm.pbf` extract (plus optional Copernicus DEM elevation tiles and GTFS transit feeds) into a memory-mapped `.swmap` file and serves an HTTP `/v1` API with turn-by-turn directions, per-stretch bike infrastructure, signaled vs. unsignaled busy crossings, walking-side modeling, live custom-profile customization, round trips, isochrones, map-matching, matrices, and RAPTOR transit journeys.

> **Platform & toolchain:** Linux and macOS (Unix `pread`/`mmap`), Rust **1.88+** (2024 edition). Windows is not currently supported.
>
> **Open-source foundations:** Bike, foot, and car street classification and turn instructions build on modified ports of [GraphHopper 11.1](https://github.com/graphhopper/graphhopper) and [OSRM](https://github.com/Project-OSRM/osrm-backend); see [NOTICE](NOTICE) for full attributions and terms.

---

## Why another routing engine?

General-purpose engines optimize primarily for driving time; cycling and walking are usually layered on top as edge multipliers. Sidewinder was built from the ground up for getting around cities without a car, while still handling driving when needed:

| Capability | Sidewinder | OSRM | Valhalla | GraphHopper | BRouter |
|---|---|---|---|---|---|
| **Direction-aware bike infrastructure** (contraflow, one-side tracks, buffers, separation) | Native (6-rule OSM parser) | Basic tags | Moderate | Moderate | Profile scripts |
| **Busy crossings & traffic lights** (priced in search + returned with street lanes/speed) | Native + returned in API | Turn penalties | Crossing penalties | Turn/node costs | Node costs |
| **Walking-side modeling** (stays on one side of busy roads; pays to cross without a light) | Native state-expanded | No | No | No | No |
| **Live custom profiles at continental scale** | CCH potentials + on-demand background customization | Rebuild CH / MLD | Dynamic costing (slower long legs) | LM / custom models | Dynamic A* (slow long legs) |
| **Turn cues** ("Take the 2nd left", "Turn left at Coffee Shop") | Native ordinal + `--place-list` landmark cues | No | No | No | No |
| **GTFS transit + bike/walk access** | Built-in RAPTOR on rider's exact street profile | External | Separate transit tiles | External / PT module | No |
| **Deployment footprint** | 1 static Rust binary + mmap `.swmap` | C++ toolchain + RAM | C++ tiles + toolchain | JVM + heap | JVM |

---

## Scale & Benchmarks

Maps are flat little-endian arrays laid out along a Hilbert curve and memory-mapped at startup. Loading is instantaneous, and the server pages in only the tiles touched by active requests.

| Region (Geofabrik `.osm.pbf`) | Junctions | Build / Order (10 cores) | Customize 1 profile | Query Hierarchy + 1 Profile | Typical Query Latency |
|---|---:|---:|---:|---:|---:|
| **Tower Grove fixture** (bundled) | ~6.8 k | <0.2 s | <0.01 s | <1 MB | <1 ms |
| **Missouri** (US state) | 2.07 M | 9.8 s (order + contract) | ~1.0 s | 55 MB + ~30 MB | 2–15 ms (urban) |
| **California** (large state) | 6.52 M | 43 s (order + contract) | ~3.7 s | 191 MB + ~112 MB | <450 ms exact (330–560 km) |
| **North America** (20.5 GB PBF) | ~105 M | ~43 min build (32 GB peak RSS) | ~5 min | ~19 GB `.swmap` | ~20 ms p50 (urban) |

*Transit (RAPTOR):* full-country Netherlands GTFS (744 k trips, 75 k stops) compiles into a 35.7 MB timetable in ~7 s; end-to-end transit queries with street access/egress run in ~110 ms median on foot.

See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) and [`bench/`](bench/README.md) to run reproducible latency, memory, and route-quality benchmarks on your own hardware and compare against local Dockerized GraphHopper, Valhalla, or OSRM.

---

## Quickstart: extract to routed API in 2 minutes

The commands below use the bundled St. Louis Tower Grove Park extract (`tests/fixtures/tower-grove.osm.pbf`). Swap in any city, state, or country `.osm.pbf` from [Geofabrik](https://download.geofabrik.de/).

### 1. Build `sidewinder`

```sh
cargo build --release
export PATH="$PWD/target/release:$PATH"
sidewinder --version
```

### 2. Fetch elevation (optional, recommended for biking)

`sidewinder fetch-dem` downloads missing 1° [Copernicus DEM](https://registry.opendata.aws/copernicus-dem/) GeoTIFFs directly from the public AWS buckets in pure Rust (HTTPS, SHA-256 verified, skips existing tiles):

```sh
sidewinder fetch-dem --pbf tests/fixtures/tower-grove.osm.pbf --out data/dem
```

*(You can also pass `--bbox -90.35,38.55,-90.15,38.72` or `--graph maps/region.swmap`.)*

### 3. Build the map, areas, hierarchy, and OSM places

```sh
mkdir -p maps
sidewinder build --pbf tests/fixtures/tower-grove.osm.pbf --dem data/dem --region demo --out maps/region.swmap
sidewinder areas --graph maps/region.swmap --pbf tests/fixtures/tower-grove.osm.pbf
sidewinder hierarchy --graph maps/region.swmap --customize safer,direct,explore,walk-direct,car
sidewinder extract-places --pbf tests/fixtures/tower-grove.osm.pbf --region demo --out maps/places.geojson
```

*(Skip `--dem data/dem` if you want a flat map with zero network downloads. `scripts/build-region.sh` automates the full pipeline for any region.)*

### 4. Route on the command line

```sh
sidewinder route --graph maps/region.swmap --mode bike --profile safer \
  --from -90.2432,38.6036 --to -90.2600,38.6080
```

```text
1.88 km, 7 min, up 14 m, down 15 m; 668 directions settled in 1.2ms ...
      16 m  [  0] Continue
      79 m  [ -2] Turn left
      96 m  [  2] Turn right onto South East Drive
```

### 5. Serve the HTTP API

```sh
sidewinder serve --graph maps/region.swmap --place-list maps/places.geojson --port 8780
```

Query a Safer bike route with ordinal + landmark cues:

```sh
curl -s http://127.0.0.1:8780/v1/route \
  -H 'Content-Type: application/json' \
  -d '{
    "waypoints": [[-90.2432, 38.6036], [-90.2600, 38.6080]],
    "mode": "bike",
    "profile": "safer",
    "cues": ["ordinal", "landmark"]
  }' | jq '{distance, duration, ascent, infra, crossings: .crossings[:1], steps: .steps[:2]}'
```

```json
{
  "distance": 1882,
  "duration": 421,
  "ascent": 14,
  "infra": [
    { "from": 0, "to": 6, "kind": "none" },
    { "from": 6, "to": 28, "kind": "path" }
  ],
  "crossings": [
    {
      "at": 412,
      "point": [-90.24321, 38.60612],
      "street": "Arsenal Street",
      "class": "secondary",
      "signal": true,
      "lanes": 4,
      "maxspeed": 56
    }
  ],
  "steps": [
    { "maneuver": "depart", "text": "Continue", "distance": 16, "duration": 4 },
    { "maneuver": "left", "text": "Take the 1st left", "distance": 79, "duration": 18 }
  ]
}
```

Open [`examples/maplibre.html`](examples/maplibre.html) in a browser to click points and visualize routes, bike infrastructure, and signaled/unsignaled crossings against your local server, or run `./examples/quickstart.sh` to exercise the whole flow in one command.

### 6. Add public transit (optional)

Build a timetable from a local GTFS archive (or a multi-feed ledger, see [`tests/fixtures/transit/feeds.json`](tests/fixtures/transit/feeds.json)) and start the server with `--transit`:

```sh
sidewinder transit build --gtfs feed.zip --graph maps/region.swmap
sidewinder serve --graph maps/region.swmap --transit --port 8780
```

### 7. Run with Docker

```sh
docker compose up --build
```

See [Dockerfile](Dockerfile), [docker-compose.yml](docker-compose.yml), and [contrib/sidewinder.service](contrib/sidewinder.service) for production container and systemd deployments.

---

## Authentication & Multi-Region Serving

- **Local development:** without `SIDEWINDER_API_KEYS` or `--clients`, the server answers every request and logs a startup warning.
- **Static API keys:** set `SIDEWINDER_API_KEYS="key1,key2"` and pass `Authorization: Bearer <key>`.
- **Per-client plans, rate limits, & browser CORS keys:** manage a hashed `clients.json` store with `sidewinder clients` (`init`, `add`, `add-key --origin https://app.example.com`, `set-plan`, `revoke`) and pass `serve --clients clients.json` (hot-reloaded every 5 s).
- **Multiple regions:** repeat `--graph` on `sidewinder serve`, one `.swmap` per region (`build --region <name> --area <poly.geojson>` assigns ownership).

---

## Workspace Layout

| Path | Description |
|---|---|
| `crates/osm` (`sidewinder-osm`) | Parallel PBF reader (`pread` + `zlib-rs`), node location index, exact `i128` multipolygon assembler |
| `crates/core` (`sidewinder-core`) | `.swmap` format, profiles & cost models, A*, CCH potentials, snapping, crossings, turn instructions & cues |
| `crates/build` (`sidewinder-build`) | OSM tag classifier, country rules, Copernicus DEM reader/filter, walk & Explore map areas |
| `crates/transit` (`sidewinder-transit`) | GTFS reader, `.swmap.transit` timetable format, street-to-stop linker, RAPTOR search |
| `crates/server` (`sidewinder-server`) | Axum HTTP `/v1` API, admission/rate limits, `PlaceList` GeoJSON source, on-demand profile customizer |
| `crates/cli` (`sidewinder`) | CLI binary (`build`, `fetch-dem`, `extract-places`, `areas`, `hierarchy`, `route`, `serve`, `transit`, `info`, ...) + optional `sidewinder-tools` (`--features tools`) |
| `examples/` | Interactive [MapLibre viewer](examples/maplibre.html), [quickstart.sh](examples/quickstart.sh), and Rust library examples |
| `bench/` | Clean-room latency, memory, and multi-engine comparison harness ([bench/README.md](bench/README.md)) |
| `docs/` | [API.md](docs/API.md), [openapi.yaml](docs/openapi.yaml), [ARCHITECTURE.md](docs/ARCHITECTURE.md), [FILES.md](docs/FILES.md), [TAGS.md](docs/TAGS.md), [BENCHMARKS.md](docs/BENCHMARKS.md) |
| `guard/` & `tests/fixtures/` | Routing regression guard baseline and test OSM/GTFS fixtures |

---

## Hosted API (`sidewinder.city`)

If you'd rather not build and update planet-scale OSM, elevation, and GTFS pipelines yourself, [**sidewinder.city**](https://sidewinder.city) runs this open-source engine worldwide alongside hosted multi-source place search, geocoding, and cycling/walking vector map tiles.

---

## Development & Checks

```sh
cargo fmt --all --check
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked --release
# Optional diagnostics binary and tests:
cargo test --locked --release --features tools
```

The test suite includes the routing guard (`crates/cli/tests/guard.rs`), which checks fixed trips across every built-in profile against `guard/baseline.json`. Deliberate routing changes update the baseline with `SIDEWINDER_GUARD_UPDATE=1 cargo test --release -p sidewinder --test guard` and bump `version` in `Cargo.toml` so downstream caches invalidate cleanly.

See [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md), and [CHANGELOG.md](CHANGELOG.md).

## Licence

Licensing for this repository is being finalized prior to public release. See [NOTICE](NOTICE) for third-party code and dataset attributions and terms.
