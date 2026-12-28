# Architecture

How the Sidewinder engine turns OpenStreetMap extracts, Copernicus elevation tiles, and GTFS feeds into memory-mapped graphs and answers routing and transit requests over HTTP. See [API.md](API.md) for the `/v1` contract, [TAGS.md](TAGS.md) for every OSM tag read, and [FILES.md](FILES.md) for binary file formats.

## Pipeline Overview

```text
OSM .osm.pbf ───┬─► sidewinder fetch-dem ──────► dem/*.tif (Copernicus GLO-30/90)
                ├─► sidewinder extract-places ─► places.geojson (for --place-list)
elevation .tif ─┴─► sidewinder build ──────────► <graph>.swmap
                    sidewinder areas ──────────► <graph>.swmap.areas    (parks, busy streets, vibrant blocks)
                    sidewinder hierarchy ──────► <graph>.swmap.hier*    (CCH order, weights, .tt, .dist)
GTFS .zip ────────► sidewinder transit build ──► <graph>.swmap.transit  (RAPTOR timetable linked to graph)
                                                       │
                                                       ▼
                                       sidewinder serve ──► HTTP /v1/route, /v1/transit, ...
```

One static Rust binary, `sidewinder`, runs the entire build and serve pipeline. A graph is a flat-array container memory-mapped read-only: startup is instantaneous and the OS keeps resident only the pages active trips touch. A single server instance can load multiple regional graphs at once.

## Workspace Crates

| Crate | Responsibilities |
|---|---|
| `crates/osm` (`sidewinder-osm`) | Parallel OSM PBF reader (`pread` + `zlib-rs`, binary-search block ranges, zero-copy protobuf decoding), node coordinate index, and exact `i128` multipolygon area assembler |
| `crates/core` (`sidewinder-core`) | `.swmap` v4/v5 format & validated section loader, cost models and profiles, turn-expanded A\* search, CCH & Turn-Table CCH hierarchies, snapping, crossings, isochrones, loops, map-matching sketches, turn instructions & ordinal cues |
| `crates/build` (`sidewinder-build`) | OSM tag classifier (`tags/`), country defaults (`countries.rs`), Copernicus DEM reader & 3×3 surface-to-ground filter (`dem.rs`), walk & Explore areas (`map_areas/`), and Hilbert-ordered graph writer (`build.rs`) |
| `crates/transit` (`sidewinder-transit`) | GTFS archive & ledger reader, `.swmap.transit` timetable format, street-to-stop linker, RAPTOR journey search, and overnight last-departure solver |
| `crates/server` (`sidewinder-server`) | Axum HTTP `/v1` router, key/origin/rate/quota admission (`Keys` trait), error formatting, health, `PlaceSource` / `PlaceList` / `RefSource`, on-demand profile customizer, multi-region leg selection, and bike-share + transit journeys |
| `crates/cli` (`sidewinder`) | CLI commands (`build`, `upgrade`, `fetch-dem`, `extract-places`, `areas`, `hierarchy`, `route`, `serve`, `transit`, `info`, `elevation-cells`, `elevation-holes`, `pin`, `clients`, `usage`, ...), reusable as a Rust library; optional diagnostics binary `sidewinder-tools` behind `--features tools` |

Dependencies flow strictly downward from `cli` to `osm`, with zero external runtime services required.

## The Graph (`.swmap` v4 / v5)

**Graph representation.** Junctions and the stretches of way between them. Every way endpoint, traffic signal, crossing, barrier, and stop sign is preserved as a junction so search and turn instructions know exactly what a route passes:

- **Per way:** road class, name and ref, surface and smoothness, directional posted speed, lane counts, bike/foot/car access and one-way flags, directional bike facilities (track, protected lane, painted lane, contraflow, shared), route networks, traffic busyness level, tunnel/bridge/sidewalk/crossing attributes.
- **Per stretch:** length, ascent/descent, mean and peak grade, start/end bearings.
- **Per geometry point:** quantized elevation for route profiles.

Ways and stretches are ordered along a **Hilbert space-filling curve**, packing geographically adjacent streets into contiguous 4 KB pages so a cold query reads only a few megabytes from NVMe. Format v4 (`SWMAP004`) is written by default; `--format 5` (or `sidewinder upgrade`) writes format v5 (`SWMAP005`), splitting search arrays from geometry and cold attributes so hot routing queries touch fewer pages.

**Country rules.** Country polygons are compiled into `sidewinder-build` so left-hand traffic, national access rules (such as UK public rights of way), and default urban/rural speed limits stay consistent regardless of how an OSM extract was cut ([TAGS.md](TAGS.md)).

**Elevation.** Copernicus DEM GeoTIFF tiles (`GLO-30` at 30 m or `GLO-90` at 90 m) are fetched with `sidewinder fetch-dem` and read on demand during `sidewinder build --dem`. Because Copernicus is a digital surface model (DSM) containing tree canopies and roofs, Sidewinder applies a 3×3 minimum-then-mean morphological filter (`Filter::ErodeMean`) to approximate ground elevation and averages slope over ≥30 m stretches.

**Sidecars.** Every sidecar lives next to `<graph>.swmap` and validates the graph's 16-byte `graph_id` on load ([FILES.md](FILES.md)):
- `.areas`: busy corridors, parks (≥2,000 m²), vibrant blocks, sights, and inferred street names for unnamed sidewalks/crosswalks.
- `.hier`, `.hier.<hash>`, `.hier.<hash>.tt`, and `.hier.dist`: profile-independent contraction hierarchy order, per-profile `u16` customized potential weights, direct Turn-Table CCH weights, and symmetric physical-distance lower bounds.
- `.transit`: GTFS timetable pre-linked to street edges for foot and bike access.

## Routing & Cost Models

**Built-in profiles.** Every street-routing request specifies a `mode` (`bike`, `walk`, or `car`) and a `profile` (`cost::Params::builtin` in `crates/core/src/cost/`):

| Mode | Profile | Model ID | Summary |
|---|---|---|---|
| bike | Safer (default) | `safer` | Quiet streets and protected bikeways; avoids busy roads and unsignalized busy crossings within a bounded detour cap |
| bike | Direct | `direct` | Shortest practical bike route with light turn penalties |
| bike | Explore | `explore` | Favours parks, paths, vibrant streets, and sights while avoiding grid zigzagging |
| bike | Scofflaw | `scofflaw` | Courier-style liberties (wrong-way on quiet streets, footways, alleys, private roads) where they save real distance; every liberty is disclosed in the response |
| walk | Chill (default) | `walk-chill` | Stays off busy roads and on one side of moderate/busy streets; avoids unsignalized crossings |
| walk | Direct | `walk-direct` | Direct walk while still pricing unsignalized crossings of busy streets |
| walk | Explore | `walk-explore` | Parks, vibrant streets, and sights |
| car | Fastest, Avoid highways, Fewer turns | `car`, `car-no-highways`, `car-fewer-turns` | Empty-road driving with turn and signal waits |

**Custom profiles.** Clients can start from `blank` (minimal mode physics) or any built-in profile and adjust up to 18 bike, 16 walk, or 11 car `preferences` (`0.2` to `5.0`, quantized to 33 logarithmic steps; higher always means more of that feature). One-shot `modifiers` (`newRider`, `cargo`, `stepFree`, `avoidTolls`, `avoidFerries`), `sides`, and `avoid` heads-ups layer cleanly on top without mutating saved profiles.

**Stretch & turn costs.** Base stretch cost is `seconds / priority + distance * distance_influence / 1000` (see [NOTICE](../NOTICE) for upstream attributions), extended with:
- directional turn penalties (left turns across busy traffic cost most),
- crossing penalties for busy and moderate streets (cheaper at traffic signals),
- graded busy-street riding/walking penalties,
- explicit handling of unknown OSM tags instead of assuming fast or single-lane defaults,
- **walking sides**: state-expanded search tracking which side of a moderate/busy street a pedestrian is on, charging to cross mid-block or at unsignalized intersections.

**Lazy weights.** By default (`serve --lazy-weights` and on secondary regions), edge weights are computed on demand during search rather than storing gigabytes of precomputed edge-weight arrays per profile. What a built-in profile works out is kept in a bounded pool shared by every graph (`--weight-cache-mb`, 384 MiB by default): pages of 4096 directions' weights and times, the least recently used forgotten first, so busy cities' streets aren't worked out again on every search.

**Turn-expanded A\* search.** Search runs over directed stretches (plus via-way restriction clones and optional walking-side / pass-by stage state) so turn costs and multi-way turn restrictions are exact. Searches cap at 8 million settled directions (16 million on long legs without a tight heuristic, 64 million across a leg's retries) before returning `422 search_exhausted`.

### Long Trips: CCH Potentials

To keep continental searches fast without losing exact turns, restrictions, walking sides, or live custom profiles, Sidewinder uses **Customizable Contraction Hierarchy (CCH) potentials** as admissible A\* heuristics rather than unpacking routes directly from shortcuts:

1. **Profile-independent ordering (`<graph>.swmap.hier`):** `sidewinder hierarchy` computes a deterministic nested-dissection ordering of the junction graph using inertial flow (~4 arcs per junction) and contracts shortcuts once per graph. Saved orders (`--order-file`) are incrementally reused across daily OSM builds when topology drift stays within tolerance, and `--no-down` omits downward topology on serving graphs that do not need on-demand customization or `.tt` sidecars.
2. **Fast profile customization (`<graph>.swmap.hier.<hash>`):** `sidewinder hierarchy --customize` assigns each profile's directional stretch costs (plus minimum outgoing turn cost by bike) and runs lower-triangle relaxation in parallel, rounding down to `u16` so the resulting elimination-tree query is guaranteed to remain a lower bound.
3. **Turn-Table CCH (`<graph>.swmap.hier.<hash>.tt`, `SWTTCH01`):** `sidewinder hierarchy --turn-tables` stores non-dominated port-to-port weights per CCH arc and compact lower-loop closures on the shared `.hier` topology, answering built-in profile queries directly with exact turn costs.
4. **Physical-distance bounds (`<graph>.swmap.hier.dist`, `SWDIST01`):** `sidewinder hierarchy --distance` stores one symmetric `u16` length per CCH arc for network-distance lower bounds across rivers, coastlines, and restricted crossings.
5. **Custom-profile lower bounds (`λ`):** For any ad-hoc custom profile, `cost::lowering` computes the exact maximum factor `λ` by which any stretch can be cheaper than a customized profile in the pool, dividing that potential by `λ` so A\* remains exact.
6. **On-demand background customization (`serve --customize REGION=N`):** When enabled, custom profiles far from the built-in pool can be customized asynchronously in a bounded low-priority cache (or pre-warmed via `POST /v1/profiles/prepare`).

### Snapping, Multi-Region Routing, Pass-By & Cues

- **Snapping:** endpoints snap to the nearest eligible stretch within 500 m, excluding motorways/trunks/tunnels (for bikes/walks) and disconnected islands under 200 stretches.
- **Multi-region selection:** with multiple `--graph` files loaded, each leg picks a graph whose coverage holds both ends (preferring the graph whose `--area` owns the leg's start). Consecutive legs on different graphs join seamlessly if snaps stay within 50 m.
- **Pass-by points & `passPlaces`:** pass-by waypoints extend the search state by `(direction, passed_count)` so routes brush past waypoints without forced stops or U-turns. `passPlaces` queries a `PlaceSource` (such as `--place-list` GeoJSON from `sidewinder extract-places`), prices top candidates within a detour budget, and routes past the highest-value subset.
- **Turn instructions & cues:** turn steps assemble maneuvers along named and unnamed streets, naming unnamed sidewalks/crosswalks from their parent street and collapsing divided-road crossings into single steps. Optional `cues` add opening counts (`ordinal`, e.g., *"Take the 2nd left"*) from junction geometry and corner places (`landmark`, e.g., *"Turn left at ..."*) from the active `PlaceSource`.

## Public Transit & Bike Share

- **Transit (`sidewinder-transit`):** `sidewinder transit build` compiles GTFS archives into a memory-mapped `.swmap.transit` timetable linked to the street graph. `POST /v1/transit` runs outward/inward street trees under the rider's exact profile and settings to find reachable stops, then runs **RAPTOR** across the timetable (enforcing per-feed bike rules and accessibility) and routes final access/egress street legs.
- **Bike share & multimodal journeys (`POST /v1/journey`):** chains walk → shared-bike → walk searches across loaded GBFS dock snapshots (`serve --share`), standalone or combined with transit access/egress.

## HTTP Server Architecture (`crates/server/src/`)

`crates/server/src/lib.rs` wires `App`, the Axum `/v1` router, error responses (`Problem`), and background upkeep tasks. Every endpoint declares its path in `paths.rs`, its admission queue, and its capability gate:

| Module | Role |
|---|---|
| `admission.rs` | API key lookup, browser origin/CORS enforcement, token-bucket rate limits, daily/monthly quotas, concurrency queues, upload deadlines |
| `map.rs` | Per-region `Graph`, snapping/crossing indexes, lazy metrics, CCH potential pool, and search workspace pool |
| `shape.rs` | Route assembly, 1 m simplification, steps, road classes, bike infra spans, crossings, and Scofflaw liberties |
| `street.rs`, `profiles.rs`, `avoid.rs`, `walk_tuning.rs` | Mode/profile/preference/modifier parsing, customizer integration, heads-up overlays |
| `route.rs`, `pass_by.rs`, `pass_places.rs`, `ramps.rs`, `parks.rs`, `cues.rs` | `POST /v1/route` and route enrichment (pass-by, `passPlaces`, park names, ramp crossings, turn cues) |
| `snap.rs`, `loops.rs`, `sketch.rs`, `detours.rs`, `matrix.rs`, `annotate.rs`, `isochrone.rs`, `health.rs` | Individual `/v1/*` endpoint handlers |
| `family.rs`, `place_source.rs`, `place_list.rs`, `refs.rs`, `trip_end.rs` | Extension traits (`EndpointFamily`, `PlaceSource`, `RefSource`) and built-in GeoJSON `PlaceList` |
| `transit/`, `journey/` | `/v1/transit`, `/v1/transit/board`, `/v1/transit/sources`, `/v1/transit/last-departure`, and `/v1/journey` |
| `share.rs`, `clients.rs`, `usage.rs`, `customizer.rs` | Bike-share dock loader, `clients.json` hot-reloader, daily usage metering, background profile customizer |
