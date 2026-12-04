# Sidewinder Clean-Room Benchmarks

Reproducible latency, memory, and route-quality benchmarks using Python 3's standard library only (no `pip install` needed), open OpenStreetMap extracts, and optional local open-source containers.

## Files

- `trips.json` — public coordinate pairs within the bundled `tests/fixtures/tower-grove.osm.pbf` fixture (swap in your own `{"trip-name": [[lon1, lat1], [lon2, lat2]]}` JSON for any city or state).
- `perf.py` — runs `build`, `areas`, `hierarchy`, and `serve` on a PBF extract, recording build wall times, output sizes, warm server RSS, and HTTP p50/p95/p99 latency across modes/profiles.
- `quality.py` — queries a running Sidewinder server and reports busy-street share, bike-infrastructure share, signaled vs. unsignaled busy crossings, distance, and turns/km.
- `compare.py` — compares Sidewinder against local open-source **GraphHopper**, **Valhalla**, and/or **OSRM** servers on identical `trips.json` pairs, scoring every engine's returned geometry through Sidewinder's `POST /v1/annotate` endpoint so all engines are measured with the exact same street/crossing ruler.

## Quick Run on the Bundled Fixture

```sh
cargo build --release
python3 bench/perf.py \
  --bin ./target/release/sidewinder \
  --pbf tests/fixtures/tower-grove.osm.pbf \
  --trips bench/trips.json
```

Or against an already-running local server:

```sh
python3 bench/quality.py --url http://127.0.0.1:8780 --trips bench/trips.json --mode bike --profile safer
```

## Comparing Against Local OSS Engines (Docker)

To compare Sidewinder against open-source GraphHopper 11.1, Valhalla, and OSRM on any Geofabrik extract (for example `region.osm.pbf` in `./data`):

### 1. Sidewinder (port `8780`)

```sh
./scripts/build-region.sh ./data/region.osm.pbf ./data/out --region bench --no-dem
./target/release/sidewinder serve --graph ./data/out/bench.swmap --port 8780
```

### 2. GraphHopper 11.1 (port `8989`)

```sh
docker run --rm -p 8989:8989 \
  -v "$PWD/data:/data" \
  israelhikingmap/graphhopper:11.1 \
  --input /data/region.osm.pbf --host 0.0.0.0 --port 8989
```

### 3. Valhalla (port `8002`)

```sh
docker run --rm -p 8002:8002 \
  -v "$PWD/data:/custom_files" \
  ghcr.io/gis-ops/docker-valhalla/valhalla:latest
```

### 4. OSRM (bicycle profile, port `5000`)

```sh
docker run --rm -v "$PWD/data:/data" ghcr.io/project-osrm/osrm-backend \
  osrm-extract -p /opt/bicycle.lua /data/region.osm.pbf
docker run --rm -v "$PWD/data:/data" ghcr.io/project-osrm/osrm-backend \
  osrm-partition /data/region.osrm
docker run --rm -v "$PWD/data:/data" ghcr.io/project-osrm/osrm-backend \
  osrm-customize /data/region.osrm
docker run --rm -p 5000:5000 -v "$PWD/data:/data" ghcr.io/project-osrm/osrm-backend \
  osrm-routed --algorithm mld /data/region.osrm
```

### 5. Run the comparison

```sh
python3 bench/compare.py \
  --sidewinder http://127.0.0.1:8780 \
  --graphhopper http://127.0.0.1:8989 \
  --valhalla http://127.0.0.1:8002 \
  --osrm http://127.0.0.1:5000 \
  --trips bench/trips.json \
  --mode bike \
  --profile safer
```

Pass any subset of `--graphhopper`, `--valhalla`, `--osrm` alongside `--sidewinder`. Use `--out report.json` to save full per-trip results.
