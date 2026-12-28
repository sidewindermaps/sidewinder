# Files

What the Sidewinder engine reads and writes. Binary routing graphs (`.swmap`) and sidecar files are versioned and linked by a 16-byte content `graph_id`: a file built for an older format or a different graph is refused with a clear reason ("rebuild it with this version"), never silently misread. Binary byte layouts belong to the engine code named below and are not a wire-stability promise across major format cuts.

## Inputs

| File | Read by | Description |
|---|---|---|
| `*.osm.pbf` | `build`, `areas`, `character`, `fetch-dem`, `extract-places` | OpenStreetMap extract (city, state, country, or continent). [Geofabrik](https://download.geofabrik.de/) publishes daily extracts; `osmium extract` cuts custom regions |
| Directory of `*.tif` | `build --dem` | Copernicus DEM elevation GeoTIFFs, one per 1° square: `Copernicus_DSM_COG_10_<N\|S><lat>_00_<E\|W><lon>_00_DEM.tif` (GLO-30) or `COG_30` (GLO-90), named by south-west corner. `sidewinder fetch-dem` downloads missing tiles automatically; `sidewinder elevation-cells` lists required squares. Squares without tiles read as flat |
| GeoJSON polygons | `build --area`, `build --within` | Region ownership polygon (controls which graph serves a trip when multiple regions overlap) and coverage clip polygons |
| GTFS `.zip` archive or feed ledger JSON | `transit build` | Single local GTFS archive (`--gtfs feed.zip`) or multi-feed ledger (`--feeds feeds.json`, `<feed_dir>/<id>/gtfs.zip`; see [`tests/fixtures/transit/feeds.json`](../tests/fixtures/transit/feeds.json)) |
| Areas places file (`SWPLAC04`) | `areas --places` | Optional binary file supplying curated sights and independent vibrant places for `Explore` (format below) |
| GeoJSON character overlay | `character --from` | Optional GeoJSON `FeatureCollection` (`<path>:<channel>`, repeatable) supplying Point, Polygon, or MultiPolygon features for built-in or custom street-character channels |
| GeoJSON places file | `serve --place-list` | Places used by `passPlaces`, corner `cues`, and `ref` stops ([API.md](API.md#a-places-file-serve---place-list)). Generated from OSM via `sidewinder extract-places` or authored by hand |
| Bike-share docks (JSON) | `serve --share` | Regional bike-share dock snapshot (from GBFS `station_information`) |
| `clients.json` | `serve --clients` | Hashed API keys, allowed browser origins, and rate-limit plans managed by `sidewinder clients` and hot-reloaded every 5 s |
| Walking parameters (JSON) | `serve --walk-params` | Experimental fixed walking parameter overrides (loopback servers only) |

## Outputs

A built routing graph is `<name>.swmap`; every sidecar built for it sits alongside it with a matching prefix and verifies the graph's 16-byte `graph_id` on load.

| File | Written by | Description |
|---|---|---|
| `<graph>.swmap` | `build`, `upgrade` | The routing graph (`SWMAP004` default, or `SWMAP005` hot/cold layout via `build --format 5` / `sidewinder upgrade`): junctions, stretches, way attributes, Hilbert-ordered geometry, elevation, snapping index, crossings, turn restrictions, coverage grid, and JSON `meta` (`sidewinder info` inspects it) |
| `<graph>.swmap.areas` | `areas` | Walk and Explore areas: busy corridors, parks, vibrant blocks, sights, and inferred names for unnamed paths/crosswalks |
| `<graph>.swmap.char` | `character` | Street-character sidecar (`SWCHAR01`): sparse rank/select 4-bit per-channel stretch scores (up to 16 channels: 6 built-in plus up to 10 custom) and optional time-of-day activity periods (format below) |
| `<graph>.swmap.hier` | `hierarchy` | Profile-independent junction order (`ORDER_VERSION = 2` folded nested dissection: bounded dead-end peeling + degree-2 chain contraction) and contraction shortcuts shared by every mode and profile (`--no-down` omits downward topology to save ~55% disk/memory and is fully compatible with scalar customization, `SWDIST01`, `SWTTCH02`/`SWTTCH03`, and on-demand customizers; only legacy `SWTTCH01` requires downward topology) |
| `<graph>.swmap.hier.<16 hex>` | `hierarchy --customize` | One profile's customized `u16` potential weights (`SWWGHT04`, with split-turn `a + b` residuals folded in for bike and car) on the hierarchy, named by canonical SHA-256 hash of its parameters |
| `<graph>.swmap.hier.<16 hex>.tt` | `hierarchy --turn-tables` | Direct node-level Turn-Table CCH sidecar: `SWTTCH01` (`--tt-format 1`, legacy), `SWTTCH02` (`--tt-format 2`, hybrid hot/cold layout with embedded turn tables and `O(1)` witness pointers, `--no-down` compatible), or `SWTTCH03` (`--tt-format 3` / `<base>-parametric`, hybrid hot/cold 1D piecewise-linear concave lower envelopes over `distance_influence ∈ [d_min, d_max]` with exact pinned detour-cap rungs, `--no-down` compatible) |
| `<graph>.swmap.hier.dist` | `hierarchy --distance` | Symmetric physical-distance CCH sidecar (`SWDIST01`), storing one `u16` downward-rounded length per arc on the shared `.hier` topology for network-distance lower bounds |
| `<graph>.swmap.transit` | `transit build`, `transit link` | Linked public transit timetable (`transit link` re-links an existing timetable to a newer graph build) |
| `<order>.order` | `hierarchy --order-file` | Optional saved junction order reused across daily OSM updates when topology drift stays within tolerance |

## Binary Sections Container

The graph and all its sidecars share one container layout (`crates/core/src/sections.rs`):

- An 8-byte format magic (`SWMAP004`, `SWMAP005`, `SWAREA04`, `SWCHAR01`, `SWHIER04`, `SWWGHT04`, `SWTTCH01`, `SWTTCH02`, `SWTTCH03`, `SWDIST01`, `SWORD004`, `SWTRNS04`, `SWPLAC04`)
- A section count (`u64`, little-endian)
- A table of 32-byte section entries: 16-byte NUL-padded ASCII name, `u64` byte offset, `u64` byte length
- Section payloads aligned to 64-byte cache-line boundaries; `.swmap` and its sidecars store the 16-byte SHA-256 `graph_id` digest in a dedicated `graph_id` section (checked on load against the `.swmap`)

The server memory-maps each file read-only and casts sections in place via `bytemuck::try_cast_slice`, validating bounds and cross-section invariants on load. Unknown sections from newer compatible builds are skipped; incompatible format magics or mismatched `graph_id` values fail cleanly on load.

| Magic | File |
|---|---|
| `SWMAP004` | `<graph>.swmap` (graph format v4, default) |
| `SWMAP005` | `<graph>.swmap` (graph format v5, hot/cold memory-mapped layout via `build --format 5` or `upgrade`) |
| `SWAREA04` | `<graph>.swmap.areas` |
| `SWCHAR01` | `<graph>.swmap.char` |
| `SWHIER04` | `<graph>.swmap.hier` |
| `SWWGHT04` | `<graph>.swmap.hier.<hash>` |
| `SWTTCH01` | `<graph>.swmap.hier.<hash>.tt` (turn-table CCH v1, legacy) |
| `SWTTCH02` | `<graph>.swmap.hier.<hash>.tt` (turn-table CCH v2 locality-first hot/cold layout via `--tt-format 2 [--tt-hot-min N]`, `--no-down` compatible) |
| `SWTTCH03` | `<graph>.swmap.hier.<hash>.tt` (parametric turn-table CCH v3 over `distance_influence`, hybrid hot/cold layout via `--turn-tables safer-parametric` / `--tt-format 3`, `--no-down` compatible) |
| `SWDIST01` | `<graph>.swmap.hier.dist` |
| `SWORD004` | Saved junction order (`hierarchy --order-file`) |
| `SWTRNS04` | `<graph>.swmap.transit` |
| `SWPLAC04` | Optional areas places input (`areas --places`) |

## Areas Places File (`SWPLAC04`)

Optional input read by `sidewinder areas --places` (`crates/build/src/map_areas/places.rs`, `PlacesAreas`), using the sections container with magic `SWPLAC04`:

| Section | Contents |
|---|---|
| `meta` | JSON with `format` (`4`), `sights` count, `vibrant` count, and any custom provenance metadata |
| `sights` | 12-byte records: longitude and latitude in degrees × 10⁷ (`i32` each), detour score × 10 (`u8`, 40–100), kind (`u8`: 0 other, 1 art, 2 history, 3 nature, 4 view, 5 water, 6 odd), 2 padding bytes |
| `vibrant` | Vibrant place points: longitude and latitude in degrees × 10⁷ (`i32` each) |

If an `--areas --places` file is missing or unreadable, Sidewinder logs a warning and falls back to computing vibrant blocks from the OSM extract alone.

## Street-Character Sidecar (`SWCHAR01`)

Optional sidecar written by `sidewinder character` (`crates/core/src/graph/character.rs`, `CharacterData`), using the sections container with magic `SWCHAR01`:

| Section | Contents |
|---|---|
| `graph_id` | 16-byte SHA-256 `graph_id` matching the parent `<graph>.swmap` |
| `char_id` | 16-byte SHA-256 content digest (`sidewinder:char_id:v1\0`) over `channels`, `active_bits`, `values`, and (when present) `tod_periods` |
| `meta` | Canonical JSON object (≤ 4 MiB) with `format` (`1`), hex `graph_id` and `char_id`, and build provenance (`activeEdges`, `builtAt`, `channels` stats, `nEdges`, `source`, optional `pbf`) |
| `channels` | JSON array (≤ 64 KiB) of 1–16 `ChannelMeta` objects (`{"id", "builtin"?}`): up to 6 canonical built-in channels (`0` `vibrant`, `1` `indie`, `2` `nightlife`, `3` `food`, `4` `culture`, `5` `waterfront`) plus up to 10 custom channels (`[a-z][a-z0-9_-]{0,31}`, excluding reserved names) |
| `active_bits` | 1-bit occupancy bitmap (`[u64]`, little-endian, `ceil(n_edges / 64)` words; trailing bits past `n_edges` are `0`): bit `e & 63` of word `e >> 6` is set iff stretch `e` has at least one non-zero channel score |
| `rank_dir` | 512-edge superblock cumulative popcount directory (`[u32]`, little-endian, `ceil(n_edges / 512) + 1` entries): `rank_dir[0] == 0`, each entry holds the active-stretch count before that superblock, and the last entry equals `n_active` |
| `values` | Packed 4-bit nibbles (`0..=15`, normalized as `nibble / 15.0`) for active stretches only (`n_active × ceil(channels.len() / 2)` bytes): even slot `2k` in the low nibble (`byte & 0x0f`), odd slot `2k + 1` in the high nibble (`byte >> 4`), trailing unused high nibble `0` for odd channel counts |
| `tod_periods` *(optional)* | Packed 4-bit time-of-day activity nibbles `[morning, day, evening, late]` (`0..=15`) aligned 1:1 with active stretches (`n_active × 2` bytes when present, omitted when absent): byte 0 packs `morning \| (day << 4)` and byte 1 packs `evening \| (late << 4)` |

Loaded automatically when `<graph>.swmap.char` sits beside `<graph>.swmap` (`sidewinder upgrade` carries it over and re-stamps `graph_id` unless `--no-character` is passed). If a `.char` sidecar is corrupted or its `graph_id` disagrees with the graph, Sidewinder logs the error and continues without street-character data.
