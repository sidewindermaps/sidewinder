# Sidewinder

**A single-binary Rust routing engine for bikes, walks, public transit, and cars on OpenStreetMap.**

Sidewinder compiles any OpenStreetMap `.osm.pbf` extract (plus optional Copernicus DEM elevation tiles and GTFS transit feeds) into a memory-mapped `.swmap` file and serves an HTTP `/v1` API with turn-by-turn directions, per-stretch bike infrastructure, signaled vs. unsignaled busy crossings, walking-side modeling, live custom-profile customization, round trips, isochrones, map-matching, matrices, and RAPTOR transit journeys.

> **Platform & toolchain:** Linux and macOS (Unix `pread`/`mmap`), Rust **1.88+** (2024 edition). Windows is not currently supported.

---

## Why another routing engine?

Most OSM routers force a trade-off: either fast fixed-profile contraction hierarchies with basic road costs, or slower dynamic search when you want rich street comfort, custom profiles, or turn-aware routing. Sidewinder was built from the ground up for getting around cities without a car — and engineered in Rust so rich street-level routing, per-request custom profiles, and driving all run at contraction-hierarchy speed:

| Capability | Sidewinder | OSRM | Valhalla | GraphHopper | BRouter |
|---|---|---|---|---|---|
| **Direction-aware bike infrastructure** (contraflow, one-side tracks, buffers, separation) | Native (6-rule OSM parser) | Basic tags | Moderate | Moderate | Profile scripts |
| **Busy crossings & traffic lights** (priced in search + returned with street lanes/speed) | Native + returned in API | Turn penalties | Crossing penalties | Turn/node costs | Node costs |
| **Walking-side modeling** (stays on one side of busy roads; pays to cross without a light) | Native state-expanded | No | No | No | No |
| **Exact turn-aware CH & live custom profiles** | Turn-Table CCH (`.tt`) + CCH potentials + `.hier.dist` + on-demand customizer | Fixed CH / MLD | Dynamic costing (slower long legs) | Fixed CH or slower LM custom models | Dynamic A* (slow long legs) |
| **Turn cues** ("Take the 2nd left", "Turn left at Coffee Shop") | Native ordinal + `--place-list` landmark cues | No | No | No | No |
| **GTFS transit + bike/walk access** | Built-in RAPTOR on rider's exact street profile | External | Separate transit tiles | External / PT module | No |
| **Deployment footprint** | 1 static Rust binary + hot/cold mmap `.swmap` | C++ toolchain + RAM | C++ tiles + toolchain | JVM + heap | JVM |

---

## Scale & Benchmarks

Graphs are laid out along a Hilbert curve in a memory-mapped format (`SWMAP004` by default, or `SWMAP005` hot/cold layout via `build --format 5` / `sidewinder upgrade`). Loading is instantaneous, and the server pages in only the regions touched by active requests.

### Clean-room competitor comparison (Missouri, 6-CPU Linux `arm64`, warm HTTP p50)

All engines built from the same Geofabrik `missouri-latest.osm.pbf` (`190 MB`, `2.07 M` junctions, no DEM) and benchmarked over persistent loopback HTTP/1.1 (`127.0.0.1`; measured on Sidewinder `3.1.2`, current release `3.2.1`). Sidewinder slim requests use `geometry: "polyline"` with `steps: true` (matching OSRM `steps=true` and GraphHopper `points_encoded=true`); default responses also include GeoJSON, street busyness classes, bike infrastructure, and named crossings.

| Workload | Sidewinder `3.1.2` *(slim / default)* | OSRM `v26.11` CH | OSRM `v26.11` MLD | GraphHopper `11.1` CH | GraphHopper `11.1` LM | Valhalla `3.9.1` |
|---|---:|---:|---:|---:|---:|---:|
| **Car, 5 km / 60 km / 467 km** (`car.tt`) | **`0.39` / `0.65` / `1.55 ms`** *(`0.40` / `0.72` / `1.75`)* | `0.44` / `1.01` / `2.24 ms` | `0.40` / `1.04` / `2.85 ms` | `1.19` / `2.23` / `3.39 ms` | `1.97` / `23.4` / `24.5 ms` | `5.88` / `10.4` / `17.1 ms` |
| **Bike direct, 8 km / 124 km / 508 km** (`direct.tt`) | **`0.71` / `1.46` / `3.29 ms`** *(`0.76` / `2.00` / `5.63`)* | `0.62` / `2.29` / `5.75 ms` | `1.35` / `3.60` / `7.85 ms` | `1.43` / `2.88` / `6.19 ms` | `4.72` / `6.22` / `53.6 ms` | `10.8` / `113` / `424 ms` |
| **Bike safety, 8.5 km** (`safer.tt`) | **`0.72 ms`** *(full comfort + crossings)* | — | — | — | — | `10.4 ms` |
| **Bike custom per-request, 8 / 124 / 508 km** | **`1.84` / `66.0` / `146 ms`** | — | — | — | `7.86` / `96.8` / `403 ms` | `11.0` / `103 ms` / — |
| **City walk, 2.5 km** | **`0.39` / `0.41 ms`** | — | — | — | `1.78 ms` | `3.83 ms` |
| **Bike matrix `1×8` / `1×20`** (`direct`, no `.tt`) | **`1.16–1.34` / `2.36–2.71 ms`** | `1.43` / `3.36 ms` | `3.65` / `6.34 ms` | — | — | `21.3` / `27.6 ms` |
| **20-min bike isochrone (3 bands)** | `48–54 ms` *(barrier-aware)* | — | — | — | `232 ms` | **`21.7 ms`** *(coarse grid)* |
| **Build time (6 CPUs) & warm RSS** | **`21.7 s` (`721 MiB`)** *(`37.9 s`, `905 MiB` + 2 `.tt`)* | `283 s` (`1.20 GiB`, 1 prof) | `93.7 s` (`1.24 GiB`, 1 prof) | `97–338 s` (`2.7–3.0 GiB`) | *(same)* | `61.5 s` (`4.66 GiB`) |

*Trade-offs and caveats:* Turn-Table CCH (`.tt`) accelerates configured built-in profiles and requires additional disk space (`~76–129 MB` per profile on Missouri, `~4.0–7.2 GB` on North America); profiles without `.tt` use CCH potentials (`2–23 ms` on Missouri). OSRM CH remains faster for very large `N×N` many-to-many matrices, Valhalla's coarser contour grid is faster for isochrones, and Sidewinder does not model live traffic feeds or commercial truck/VRP fleet dispatch.

### Regional & continental footprint

| Region (Geofabrik `.osm.pbf`) | Junctions | Build / Order | Customize 1 profile | Graph Footprint | Typical Query Latency |
|---|---:|---:|---:|---:|---:|
| **Tower Grove fixture** (bundled) | ~6.8 k | <0.2 s | <0.01 s | <1 MB | <1 ms |
| **Missouri** (US state, 6 CPUs) | 2.07 M | 21.7 s (full build + 8 CCH) | ~0.7 s | 735 MB (all modes + 8 CCH) | 0.4–3.3 ms (with `.tt`) |
| **California** (large state, 10 CPUs) | 6.52 M | 43 s (order + contract) | ~3.7 s | 191 MB `.hier` + ~112 MB/prof | <450 ms exact (330–560 km) |
| **North America** (20.5 GB PBF, 12 threads) | ~105 M | ~43 min build (32 GB peak RSS) | ~22 s (weights) / ~4–7 min (`.tt`) | ~20.1 GiB `.swmap` (`SWMAP005`) | ~13–16 ms p50 (30 US metros, before `.tt`) |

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

### 3. Build the graph, areas, hierarchy, and OSM places

```sh
mkdir -p maps
sidewinder build --pbf tests/fixtures/tower-grove.osm.pbf --dem data/dem --region demo --out maps/region.swmap
sidewinder areas --graph maps/region.swmap --pbf tests/fixtures/tower-grove.osm.pbf
sidewinder hierarchy --graph maps/region.swmap --customize safer,direct,explore,walk-direct,car
sidewinder extract-places --pbf tests/fixtures/tower-grove.osm.pbf --region demo --out maps/places.geojson
```

*(By default `build` writes `SWMAP004`; pass `--format 5` or run `sidewinder upgrade` for the `SWMAP005` hot/cold layout. Skip `--dem data/dem` for a flat graph with zero network downloads. `scripts/build-region.sh` automates the full pipeline for any region.)*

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
  "distance": 1883,
  "duration": 417,
  "ascent": 14,
  "infra": [
    [6, 28, "path", "Tower Grove Park Path"]
  ],
  "crossings": [
    {
      "index": 12,
      "coord": [-90.24321, 38.60612],
      "street": "Arsenal Street",
      "class": "secondary",
      "kind": "cross",
      "light": true,
      "lanes": 4,
      "maxspeed": 56
    }
  ],
  "steps": [
    {
      "from": 0,
      "to": 2,
      "maneuver": "continue",
      "street": "",
      "roadClass": "residential",
      "traffic": "quiet",
      "distance": 16,
      "duration": 4,
      "text": "Continue"
    },
    {
      "from": 2,
      "to": 6,
      "maneuver": "left",
      "street": "",
      "roadClass": "residential",
      "traffic": "quiet",
      "distance": 79,
      "duration": 18,
      "ordinal": { "n": 1, "counts": "streets" },
      "text": "Take the next left"
    }
  ]
}
```

Serve the repo root over loopback HTTP (`python3 -m http.server 8080`) and open `http://127.0.0.1:8080/examples/maplibre.html` in a browser (browsers block `file://` `Origin: null` under local CORS) to click points and visualize routes, bike infrastructure, and signaled/unsignaled crossings against your local server, or run `./examples/quickstart.sh` to exercise the whole flow in one command.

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
| `examples/` | Interactive [MapLibre viewer](examples/maplibre.html) and [quickstart.sh](examples/quickstart.sh) (Rust library examples live in `crates/core/examples/` and `crates/osm/examples/`) |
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
cargo test --locked --release -p sidewinder --features tools
```

The test suite includes the routing guard (`crates/cli/tests/guard.rs`), which checks fixed trips across the built-in bike and walk profiles (plus six custom profiles) against `guard/baseline.json`. Deliberate routing changes update the baseline with `SIDEWINDER_GUARD_UPDATE=1 cargo test --release -p sidewinder --test guard` and bump `version` in `Cargo.toml` so downstream caches invalidate cleanly.

See [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md), and [CHANGELOG.md](CHANGELOG.md).

## License

Businesses can self-host Sidewinder under [AGPL-3.0-only](LICENSE), including
for paid services. If you modify the engine and serve it over a network,
offer its corresponding source to everyone interacting with it remotely.
See [licensing options](LICENSE-COMMERCIAL.md) for details and for proprietary
embedding or private hosted modifications.

We commit to keeping the complete routing and transit engine available under
AGPL-3.0-only. We will develop it here in public, including performance work,
with routing changes documented in the [changelog](CHANGELOG.md). Hosted
subscriptions and commercial licenses help fund that work. The hosted Places
index, geocoder and vector tiles are separate products.

You can reuse the standalone viewer and quickstart in [examples/](examples/)
under [MIT](examples/LICENSE). This covers those scripts and HTML only.
Engine crates and their Rust examples retain the engine terms. Third-party
code and data keep their [own terms](NOTICE).
