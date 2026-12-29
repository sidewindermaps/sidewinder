# Changelog

Notable changes to the Sidewinder routing engine and `/v1` HTTP API.

The engine `version` in `Cargo.toml`, `GET /v1/health`, and every response's `meta.version` bumps whenever a change alters route answers on the same graph, so clients caching by `(version, maps[].builtAt)` never serve stale routes.

## [3.6.1]

- With `serve --place-list`, `passPlaces` now skips local GeoJSON places when `openAt` and `openFilter: "open"` require known opening hours. The file format has no hours, so the default `openOrUnknown` still includes matching places.

## [3.6.0]

**`SWTTCH03` parametric turn-table CCH over `distance_influence`, streaming multifrontal parametric customization, exact pinned detour-cap rungs, and full direct query / RPHAST / CLI / Pool integration.**

- **`SWTTCH03` parametric turn-table CCH format and streaming builder (`sidewinder-core`, `sidewinder`):** Added the `SWTTCH03` hybrid hot/cold junction-grouped parametric turn-table CCH sidecar format (`--turn-tables safer-parametric` / `<base>-range-<dmin>-<dmax>`, `--tt-format 2|3`, compatible with `--no-down` hierarchies and `sidewinder pin --warm`). Stores 1D piecewise-linear concave lower envelopes `C(d) = w0 + l * d` over a continuous `distance_influence` interval `[d_min, d_max]` using exact rung-pinned relative-error thinning (`0.000%` exact at pinned detour-cap rungs `[200, 400, 800, 1600, 3200, 6400]`, with off-rung thinning governed by `online_eps = 1e-4` deferred large-front guard + `td_eps = 1e-3` top-down thinning per pass—note that successive passes can theoretically compound slightly past `0.1%` on unpinned values), a compact sharded `ParamLoopStore`, bounded-RAM multifrontal bottom-up/top-down elimination with large-front online thinning guard (`DEFAULT_PARAM_ONLINE_EPS = 1e-4`, `online_min_segs = 2`), and strict bounds-checked hot/cold record decoders.
- **Direct parametric query, 2D `(w0, l)` witness unpacking, RPHAST, and Pool integration (`sidewinder-core`, `sidewinder-server`):** Added `SWTTCH03` bidirectional elimination-tree routing (`route_v3`), zero-copy hot/cold envelope evaluation, 2D `(w0, l)` + `d`-eval shortcut and lower-loop excursion unpacking with cold `MADV_WILLNEED` prefetching, `SWTTCH03` RPHAST (`SharedForwardQuery`, `TurnTableTargetSelection`, `TurnTableRphastQuery`), exact pinned-rung zero-touch certification (`ParametricSpec::is_pinned_exact`), bisection soundness gating in `plan::capped_inner` for unpinned `SWTTCH03` rungs, and isolated `Pool::order` handling so V2/V3 tables never pin inverse rank arrays.
- **CLI mixed turn-table defaults (`sidewinder`):** Defaulted `--tt-format` to `2` when mixing parametric and scalar `--turn-tables` profiles (e.g. `--no-down --turn-tables safer-parametric,car,direct`) and `3` when all requested `--turn-tables` profiles are parametric.
- Existing `SWMAP004`/`SWMAP005`, `SWAREA04`, `SWCHAR01`, `SWHIER04`, `SWDIST01`, `SWTRNS04`, and `SWWGHT04`/`SWTTCH01`/`SWTTCH02` files remain 100% compatible without rebuild.

## [3.5.4]

**`SWTTCH02` on-demand turn-table customization, `--no-down` hierarchies everywhere, exact Turn-Table CCH zero-touch optimality certificates, per-arc `Mix2` potential blending, and deferred detour-cap route assembly.**

- **`SWTTCH02` dynamic customizer and `--no-down` hierarchies (`sidewinder-core`, `sidewinder-server`, `sidewinder`):** Switched on-demand custom turn-table builds (`Cache::make_tt`) from `SWTTCH01` to `SWTTCH02` (`DEFAULT_HOT_MIN = 512`), eliminated persistent `Pool::order` retention (`4 * n` bytes) when no legacy V1 `.tt` is loaded, and removed the unused `down_*` topology requirement from unpruned and pruned multifrontal scalar customization, distance customization, and on-demand customizers (cutting serving `.hier` disk footprint by ~55% while preserving full backward compatibility for existing `SWTTCH01` sidecars on full hierarchies).
- **Exact Turn-Table CCH zero-touch optimality certificates (`sidewinder-core`, `sidewinder-server`, `sidewinder`):** Added certified zero-touch TT-CCH acceleration (`cost::exact_dominance` + `Metric::certifying_turn_table`) for requests with `avoid` overlays and strictly cost-increasing profiles/modifiers (`avoidTolls`, `avoidFerries`, `car-no-highways`, `newRider`, and penalty-only custom profiles matching base `distance_influence`). Whenever the base TT-CCH optimal route touches no penalized or modified edge or turn, that route is provably optimal without running A\*; otherwise search falls back cleanly to A\* (while alternative-route penalty passes bypass doomed zero-touch probes).
- **Per-arc `Mix2` potential blending and custom `distance_influence` interpolation (`sidewinder-core`, `sidewinder-server`):** Replaced dual-query vertex-level blending with single-query per-arc `ArcWeights::Mix2` mixing over unpruned `SWWGHT04` endpoints with matching finite support (`counts.none`), cutting built-in `Safer` detour-cap retry work by ~46% and reducing peak search scratch with zero extra disk; lifted the `!p.custom` gate on `Pool::blend` so compatible custom profiles with prepared bracketing rungs blend cleanly with full `Cache::touch` / `IN_USE` eviction protection.
- **Deferred detour-cap route assembly (`sidewinder-core`):** Added bit-identical `route::assembled_distance` and deferred `route::assemble` in `plan::capped_inner` and `alternatives::DetourGuard` so discarded Direct reference and intermediate retry candidates avoid geometry/elevation allocation and climbing calculation.
- Existing `SWMAP004`/`SWMAP005`, `SWAREA04`, `SWCHAR01`, `SWHIER04`, `SWDIST01`, `SWTRNS04`, and `SWWGHT04`/`SWTTCH01`/`SWTTCH02` files remain 100% compatible without rebuild; `--no-down` disk savings activate on each region's next hierarchy rebuild.

## [3.5.3]

**Multi-lane tertiary pricing in Safer, car-free and bus+bike street support, and bike-designated `living_street` speeds.**

- **Multi-lane unprotected tertiaries in Safer (`sidewinder-core`):** Added `Params::wide_tertiary_factor` (default `1.0`, omitted from serialized JSON at neutral default; set to `0.54` in `Safer`, dropping effective priority from `1.3` to `~0.70`) applying to unprotected, non-car-free `highway=tertiary` stretches with `lanes >= 4`, steering Safer bike routes off wide multi-lane downtown arterials onto parallel protected bikeways and calm streets immediately on existing graphs without changing other profiles' hierarchy keys. Threaded `wide_tertiary_factor` and car-free flags through `explain` LMDI factor decomposition, certified lowering bounds, and server metric keys.
- **Car-free and bus+bike streets (`sidewinder-build`, `sidewinder-core`):** Added `WF_CAR_FREE` and `WF_BUS_BIKE` in `SWMAP004`/`SWMAP005`'s existing `way_flags` section for bike-accessible streets closed to private motor vehicles (`motorcar=no`, `motor_vehicle=no`, `vehicle=no`, `access=no`, or bike-open `highway=busway` posted `<= 50 km/h`; excluding motorways, trunks, service roads, paths, areas, impassable ways, and `bicycle=dismount`/`use_sidepath`). On rebuilt graphs these streets carry `QUIET` traffic level, at least `1.2` base bike priority (`1.3` when pure car-free and bike-designated, respecting `optional_sidepath`), `1.25` (bus+bike) or `1.4` (pure car-free) in `Safer`, skip Explore arterial cuts, and skip traffic-driven `new_rider`, `cargo`, and `fast_road_factor` penalties.
- **Bike-designated `living_street` speeds (`sidewinder-build`):** Upgraded bike speed on explicitly bike-designated `highway=living_street` ways up to `18 km/h` (still capped by posted `maxspeed`, surface, and smoothness), leaving plain and `bicycle=yes` living streets at `12 km/h`.
- Existing `SWMAP004`/`SWMAP005`, `SWAREA04`, `SWCHAR01`, `SWHIER04`, `SWDIST01`, `SWTRNS04`, and `SWWGHT04`/`SWTTCH01`/`SWTTCH02` files remain compatible; existing `Safer` `.w` potentials bound `3.5.3` `Safer` at `λ = 1` until hierarchies are refreshed, while `WF_CAR_FREE`/`WF_BUS_BIKE`, bike-designated `living_street` speeds, and exact `Safer` `.tt` turn-table sidecars activate on each region's next rebuild.

## [3.5.2]

**Cleaner turn instructions on untagged traffic circles, ring roads, divided approaches, and restricted forks.**

- **Untagged and partially tagged traffic circles (`sidewinder-core`):** Added strict query-time geometric and topological traffic-circle detection in `instructions` (compact `45–500 m` smooth circles with `>= 0.72` isoperimetric circularity, `<= 60°` max vertex bend, `>= 40%` strictly one-way perimeter in the local driving direction, and `>= 3` external arms), emitting proper `At roundabout, take exit N` steps on urban glorietas and stitching partially tagged roundabouts while excluding rectangular blocks, two-way loops, cul-de-sacs, motorway ramps, and long ring roads. Excluded reverse edges of bidirectional (`oneway=alternating`) ring segments and opposing divided-approach carriageways at the entry vertex from inflating exit counts.
- **Redundant `Continue` and fork-cue cleanup (`sidewinder-core`):** Suppressed redundant same-name `Continue onto <street>` steps when staying straight past an angled branch (allowing signed motorway/ramp forks to promote cleanly via `car_fork` instead), filtered turn-banned arms out of `Junction::allowed` so prohibited branches do not emit spurious `Keep left`/`Keep right` cues, made forward-fork selection deterministic independent of adjacency order, ignored minor/link side branches across same-name arterial road-class transitions (`primary` <-> `trunk`), and preserved fork cues when leaving a named street whose continuation upgrades road class.
- Existing `SWMAP004`/`SWMAP005`, `SWAREA04`, `SWCHAR01`, `SWHIER04`, `SWDIST01`, `SWTRNS04`, and `SWWGHT04`/`SWTTCH01`/`SWTTCH02` files remain 100% compatible without rebuild.

## [3.5.1]

**HTTP admission and open-server hardening, exact avoid-polygon pruning and shared sweep budgets, custom-preference and highlight span correctness fixes, binary loader validation, and packaging updates.**

- **Custom-preference `budget`, trade-off profiles, and highlight spans (`sidewinder-core`, `sidewinder-server`):** Aggregated multi-class road preference families (`paths`, `residential`, `primary`) per family rather than per raw road-class slot in `evaluate_custom_preferences_at` so custom-preference `budget` routes score accurately (`paths: 5.0` reaches 100 and `paths: 0.2` drops cleanly); rejected no-op `detour`-only `budget` requests and Scofflaw character objectives on `/v1/tradeoffs` and `/v1/route` `budget`; preserved custom `character` weights and distinct `profile.id` on non-baseline `/v1/tradeoffs` `options[].profile`; prevented `summary.character.highlights[].from/to` from collapsing to zero-length spans on straight simplified streets while keeping route geometries unchanged; and remapped `summary.character.highlights[].from/to` onto caller input `line` indices in `POST /v1/annotate`.
- **Shared work budgets, avoid-polygon pruning, and place-enrichment caps (`sidewinder-core`, `sidewinder-server`):** Made pass-by legs inside `/v1/tradeoffs` and `/v1/route` `budget` sweeps share and decrement the parent `sweep_budget` with linear `meta.work` reporting; added exact R-tree polygon-vs-box pruning, work-budget charging, and a 500,000-edge cumulative inspection cap on `avoid` polygons; interned street names and deferred polyline chaining/RDP until after ranking and truncation to `limit` in `POST /v1/corridors` with cancellation checks through post-tree processing; bounded `characterPlaces: true` enrichment with a 2-second deadline, 12-query request cap, and polyline simplification (`<= 256` vertices); and added `Capability::PLACES` plan gating and pre-query cancellation checks for `characterPlaces`, `includePlaces`, and `cues: ["landmark"]` across `/v1/route`, `/v1/loop`, `/v1/tradeoffs`, `/v1/compare`, `/v1/sketch`, and `/v1/corridors`.
- **HTTP admission, public health filtering, and open-server origin/host protection (`sidewinder-server`, `sidewinder`):** Filtered unauthenticated/public `GET /v1/health` (compact and `?coverage=1`) to expose only public-audience transit feeds, `validUntil`, and coverage (omitting `transit` on internal-only regions); buffered request bodies under a dedicated upload semaphore before acquiring routing concurrency permits so slow uploads cannot starve routing workers; tightened open/keyless servers (`sidewinder demo`, `sidewinder serve` without keys) to block cross-origin browser `POST`s, preflights, remote `GET /v1/health` reads, and DNS-rebinding `Host` headers while adding repeatable `--allow-host <HOST>` for Docker service names, LAN IPs, and reverse proxies.
- **Loader, GTFS, CLI, and packaging hardening (`sidewinder-core`, `sidewinder-transit`, `sidewinder`):** Threaded deep validation into `.areas` loads and validated `bike_priority` (`0.0..=1.5`) and `maxspeed` on `.swmap` load; capped `SWCHAR01` `meta`/`channels` JSON sizes and used checked index addition; fixed a `live_up == 0` underflow in `SWTTCH02` hot-record decoding; validated `new_rider_secondary <= 1.0` in CLI `--params`; enforced a 1 MiB per-record CSV line cap and tighter table caps in GTFS zip ingestion; hardened resumable PBF downloads against `Content-Range` `u64::MAX` overflow and oversized streams; bound `docker-compose.yml` to `127.0.0.1:8780` with `--allow-host sidewinder`, tightened `.dockerignore` while retaining the demo PBF fixture, gated prerelease tags in `release.yml`, and updated `NOTICE` third-party and OSM ODbL notices.
- Existing `SWMAP004`/`SWMAP005`, `SWAREA04`, `SWCHAR01`, `SWHIER04`, `SWDIST01`, `SWWGHT04`/`SWTTCH01`/`SWTTCH02`, and `SWTRNS04` files remain 100% compatible; no rebuild required.

## [3.5.0]

**Street-character routing (`SWCHAR01` `.char` sidecars with optional time-of-day `tod_periods`), capped convex multi-channel cost model with `at` clock modulation, 8 new trade-off objectives, generalized `budget` + `preferences`/`character`, `summary.character` with named highlights, `characterPlaces`, `passPlaces.openAt` / `openFilter`, corridor-anchored `/v1/loop`, and `POST /v1/corridors`.**

- **Street-character sidecars and builder (`SWCHAR01`, `sidewinder-core`, `sidewinder-build`, `sidewinder`):** Added sparse rank/select 4-bit `.swmap.char` sidecars storing 6 built-in channels (`vibrant`, `indie`, `nightlife`, `food`, `culture`, `waterfront`) plus up to 10 self-hoster custom channels (`sidewinder character`), optional per-edge 4-period time-of-day activity nibbles (`tod_periods`: `[morning, day, evening, late]` derived from OSM `opening_hours` with category priors, smoothed on the urban network and propagated to sidewalks while excluding `waterfront`), and 1-bit occupancy fast exit so non-character routes never touch `.char` pages.
- **Capped convex street-character cost model, `at` time-of-day modulation, and certified bounds (`sidewinder-core`, `sidewinder-server`):** Replaced binary vibrant bonuses with a zero-double-count, capped convex multi-channel boost (`exp(max_b + 0.35 * (sum_b - max_b))` capped at `max(3.5, max_single_factor) <= 5.0`) paired with multiplicative avoidance (`factor^score`), `.areas`-only vibrant fallback, and `.char`-aware walking `AREA_BUSY` thresholds (`vibrant >= 0.40 || max(indie, nightlife, food) >= 0.50`). Added cyclic local wall-clock interpolation (`tod_weights_for_local_time`) and optional `at` (`YYYY-MM-DDTHH:MM[:SS]`, bike/walk only, quantized to 15-minute buckets) on `/v1/route`, `/v1/tradeoffs`, `/v1/loop`, and `/v1/corridors` attenuating urban channels by `0.35 + 0.65 * activity` while leaving `waterfront` unaffected. Upgraded built-in `explore` (`vibrant 1.5, culture 1.25, waterfront 1.6`) and `walk-explore` (`park 2.0, vibrant 1.6, culture 1.35, waterfront 1.7`). Kept `WEIGHTS_VERSION = 11` with certified lowering bounds (including time-of-day lowering safety) and conditional `char_hash` stamping on `.w` and `.tt` sidecars so `.char` refreshes never invalidate non-character profiles (`safer`, `direct`, `car`, `walk-direct`, `scofflaw`).
- **Character preferences, custom `character` weights, and `lively` deprecation (`sidewinder-core`, `sidewinder-server`):** Added `indie`, `nightlife`, `food`, `culture`, and `waterfront` preferences for `bike` (23 total) and `walk` (21 total) while preserving existing `p2-` IDs when neutral; added optional self-hoster `character` weights (`0.2..=5.0`) on `POST /v1/route`, `/v1/loop`, `/v1/tradeoffs`, `/v1/compare`, `/v1/corridors`, and `/v1/profiles/prepare` with strict map validation; removed deprecated `lively` from `GET /v1/health` `modes.*.preferences`, `takes`, and `renamed` (`{}`) while retaining quiet deprecated input parsing for 3.5.x.
- **Expanded trade-off objectives and generalized `budget` + `preferences`/`character` (`sidewinder-core`, `sidewinder-server`):** Added `vibrant`, `indie`, `nightlife`, `food`, `culture`, `green`, `waterfront`, and `quiet` objectives on `/v1/tradeoffs` and `/v1/route` `budget`; upgraded `scenic` to score sights and waterfront alongside parks, paths, and vibrant/culture corridors; lifted the restriction preventing `budget` from being combined with `preferences` or `character` when `optimize` is omitted (`budget.optimize: "custom"` with log-space interpolation and deterministic preference utility scoring).
- **Character explainability, `characterPlaces`, `passPlaces.openAt`, corridor-anchored `/v1/loop`, and `POST /v1/corridors` (`sidewinder-core`, `sidewinder-server`):** Added `summary.character` (per-channel `meters`, `share`, `intensity`, optional `custom`, and up to 5 named `highlights[]` bridged across `<= 40 m` unnamed gaps and pinned/remapped across RDP simplification and `parkNames`), `comparison.delta.character` and `divergences[].character`, 7-factor LMDI `explanation.factors.character` reconciling to `0.1 s`, `characterPlaces: true` on `POST /v1/route` and `POST /v1/loop` enriching highlight spans from a mounted `PlaceSource`, strict local wall-clock `openAt` + `openFilter` (`open` | `openOrUnknown`) on `passPlaces` and `AlongAsk`, corridor-anchored `POST /v1/loop` discovering and cycling distinct reachable character corridors by `seed` with clean geometric fallback, and `POST /v1/corridors` discovering and ranking reachable street-character corridors within `maxDuration` (`60..=3600` s) with optional `themes`, `at` activity, and deduplicated `includePlaces`.
- **A\* split-turn potentials, folded hierarchy ordering, and parallel multi-stop/trade-off routing (`sidewinder-core`, `sidewinder-server`, `sidewinder`):** Folded split-turn residuals (`a + b`) and car `least_turn` directly into `SWWGHT04` weights with zero extra disk or query overhead (1.3–2.3× faster bike A\* and 1.4–3.0× faster / 8–15× fewer-settle car A\* after refreshing `.w` sidecars); added dead-end and maximal degree-2 chain folding before nested dissection in `junction_order` (`ORDER_VERSION = 2`, 2.7–2.9× faster ordering, 24% lower ordering peak RSS, shallower elimination trees, and 34% fewer `SWTTCH02` cold-tail prefetch misses); and parallelized multi-stop `/v1/route` legs and `/v1/tradeoffs` / `budget` ladder waves via `Admission::try_helpers` (1.7–3.0× faster with byte-identical responses, plus fixed per-scope `SearchControl::is_cancelled()` propagation).
- Existing `SWMAP004`/`SWMAP005`, `SWAREA04`, `SWHIER04`, `SWDIST01`, `SWTRNS04`, and `SWWGHT04`/`SWTTCH01`/`SWTTCH02` files for non-character profiles (`safer`, `direct`, `car`, `walk-direct`, `scofflaw`) remain 100% compatible without rebuild; `explore`/`walk-explore` (new key hashes) and `.char`-dependent profiles recustomize automatically once a `.char` sidecar is added or refreshed.

## [3.4.0]

**Explainable route summaries and comparison, native alternative routes, budget-constrained and Pareto trade-off routing, GPX track auditing and local bypass repair, rectangular N×M matrices and reverse isochrones, heading-aware snapping, polygon/hard avoid exclusions, and CLI GPX I/O.**

- **Explainable route summaries, `POST /v1/compare`, and opt-in `explain: true` (`sidewinder-core`, `sidewinder-server`):** Added a standardized post-pass `summary` (`distance`, `duration`, `ascent`, `descent`, `turns`, `traffic`, `infra`, `crossings`, `surfaces` keeping unmapped OSM tags neutral under `unmapped`, and `parks`) to `/v1/route`, `/v1/annotate`, `/v1/loop`, and `/v1/sketch` (opt out via `summary: false`); added `POST /v1/compare` emitting structured shared stretches, named divergence corridors with pre-RDP pinned spans, and exact deltas reconciled against `summary`; and added opt-in `explain: true` exposing LMDI-decomposed generalized cost factors and top penalty stretches.
- **Native alternative routes (`POST /v1/route` `alternatives`, `sidewinder-core`, `sidewinder-server`):** Added hybrid bounded bidirectional plateau + iterative corridor-penalty A\* alternative generation across `bike`, `walk` (including `sides: true`), and `car` (`count` 1–3, `maxExtraDuration`, `maxStretch`, `maxOverlap`), returning 0 to `count` loop-free, detour-cap-compliant corridors evaluated under the true unpenalized profile with paired `summary` and `comparison` diffs against the primary route.
- **Budget-constrained routing and `POST /v1/tradeoffs` Pareto frontier (`sidewinder-core`, `sidewinder-server`):** Added `optimize` + `budget` (`relativeTo`, `extraDuration`, `maxDuration`, `compareBaseline`) on `POST /v1/route` and `POST /v1/tradeoffs` returning strictly monotone, non-dominated approximate Pareto trade-off curves (`comfort`, `scenic`, `flat` for bike/walk; `no-highways`, `fewer-turns`, `flat` for car) with shared request work budgets and pre-RDP pinned divergence diffs.
- **Route auditing and local bypass repair (`POST /v1/annotate` `audit`/`repair`, `sidewinder-core`, `sidewinder-server`, `sidewinder`):** Added opt-in ranked hotspot detection (`unprotected_busy`, `unsignalized_crossing`, `steps`, `rough_surface`, `steep_climb`), local calm-bypass repair suggestions honoring caller `avoid` exclusions and modifiers, stitched `repairedGeometry`, and `repairSummary`, plus CLI `--audit`, `--repair`, and `--gpx-out`.
- **Rectangular N×M matrices and reverse isochrones (`POST /v1/matrix`, `POST /v1/isochrone`):** Added rectangular `origins` × `destinations` (`durations`/`distances` 2D arrays, up to 200 per axis and 2,500 pairs, symmetric smaller-axis dispatch across Turn-Table RPHAST, shared climbs, CCH A\*, and forward/backward trees, multi-region pair grouping, and atomic Safer detour-cap slices) while preserving 1×N `from`/`to` responses unchanged; added `direction: "from" | "to"` on `POST /v1/isochrone` using backward street trees across `bike`, `walk`, and `car`.
- **Heading-aware snapping, polygon/hard `avoid` exclusions, and CLI GPX 1.1 I/O (`sidewinder-core`, `sidewinder-server`, `sidewinder`):** Added per-waypoint `heading` and `headingTolerance` on `/v1/snap`, `/v1/route`, `/v1/compare`, and `/v1/tradeoffs`; added simple polygon regions (3–64 vertices, capped area/matched edges) and `hard: true` strict exclusions on `avoid` across all street endpoints without TT-CCH bypasses or island teleportation; and added native pure-Rust GPX 1.1 export (`sidewinder route --gpx`) and `sidewinder annotate --gpx` CLI support.
- Existing `SWMAP004`/`SWMAP005`, `SWWGHT04`, `SWTTCH01`/`SWTTCH02`, `SWDIST01`, and `SWTRNS04` files remain 100% compatible; no rebuild required.

## [3.3.0]

**Opt-in `SWTTCH02` hybrid hot/cold junction-grouped Turn-Table CCH format, zero-downtime dual-format serving, and `--no-down` compatibility.**

- **Opt-in `SWTTCH02` hybrid hot/cold junction-grouped Turn-Table CCH format (`--tt-format 2`, `--tt-hot-min 512`, default remains `1`):** Orders the hot top-separator prefix (`sub_size >= hot_min`) contiguously on a 4 KiB page boundary with embedded zero-copy `T^*_v` turn matrices and packs the cold tail in descending rank order with LEB128 gaps, bit-7 `is_shortcut` flags (zero witness bytes for `WIT_DIRECT`), LEB128 shortcut `mid_pos` witnesses, embedded `node_id`, and `LoopExcursionWit` `w_pos`.
- **Zero-downtime dual-format serving & `--no-down` compatibility (`sidewinder-core`, `sidewinder-server`):** Auto-detects `SWTTCH01` and `SWTTCH02` side by side (`TurnTableRepr::V1 | V2`), eliminates `.hier` `down_*` and `Pool::order` requirements on V2 sidecars, implements `route_v2`, `O(1)` `mid_pos` shortcut + loop unpacking, V2 car private-end enclaves, V2 RPHAST (`SharedForwardQuery`, `TurnTableTargetSelection::new_v2`, `TurnTableRphastQuery`), V2 batched `MADV_WILLNEED` prefetching, lazy-load corrupt-record guards, and V2 customizer reload.
- **Streaming V2 builder & `sidewinder pin` hot-prefix warming (`sidewinder-core`, `sidewinder`):** Emits V2 records directly in Stage (b)'s streaming pipeline with byte-balanced `OutputBucketsV2` and 4 KiB-aligned `StagedWriter::reserve_aligned`; updates `sidewinder pin --warm` to warm `SWTTCH02` `hot_pin_ranges()` alongside `.hier`/`.w` fallback sections when present.
- Existing `SWMAP004`/`SWMAP005`, `SWWGHT04`, `SWTTCH01`, `SWDIST01`, and `SWTRNS04` files remain 100% compatible; no rebuild required.

## [3.2.2]

**Batched `MADV_WILLNEED` cold-trip prefetching for Turn-Table CCH queries and resumable street access trees across transit widening limits.**

- **Batched `MADV_WILLNEED` cold-trip prefetching (`sidewinder-core`):** Added warm-gated climb and wavefront unpack prefetching across `TurnTable` `Query`, `SharedForwardQuery`, `TurnTableTargetSelection`, and `TurnTableRphastQuery` with automatic Linux `mincore` ownership/writeability detection and `RUSAGE_THREAD` `ru_majflt` fallback, 128 KiB Linux readahead chunking, a 16,384-slot cold-only advised-page dedup cache, a 64 MiB per-query cap with early DFS handoff, and the `SIDEWINDER_TT_PREFETCH` toggle (`0` warm-path regression, `0 B` extra disk, bit-identical routes).
- **Resumable transit street trees and shared-transit access reuse (`sidewinder-core`, `sidewinder-server`):** Added exact Phase-1 + Phase-2-rollback + `limit_rim` resumable widening (`forward_within_resumable`, `backward_within_resumable`, `widen_within`), RAII `TransitTrees` reused across `[ACCESS_S, ACCESS_WIDE_S, ACCESS_LONG_S]`, and `WalkEndsCache` reusing plain `Ends` across shared and plain passes in `transit_with_share` (zero-diff parity).
- Existing `SWMAP004`/`SWMAP005`, `SWWGHT04`/`SWTTCH01`, `SWDIST01`, and `SWTRNS04` files remain 100% compatible; no rebuild required.

## [3.2.1]

**Supernodal multifrontal scalar/distance and streaming Turn-Table CCH customization, on-demand custom-profile `.tt` sidecars, `/v1/detours` acceleration, car private/destination enclave Turn-Table CCH routing, hierarchy/build speedups, and internal live diagnostics.**

- **Supernodal multifrontal scalar and distance customization (`sidewinder-core`):** Added supernodal multifrontal customization for scalar `SWWGHT04` weights and symmetric physical-distance `SWDIST01` sidecars with stack-safe execution, parallel scaling, and continental-size memory discipline.
- **Streaming multifrontal Turn-Table CCH (`SWTTCH01`) customizer (`sidewinder-core`, `sidewinder-cli`):** Replaced in-memory turn-table customization with a streaming multifrontal pipeline featuring bounded frontal/contribution-block memory, immediate Unix spill unlinking, and direct atomic section streaming.
- **Saved custom-profile Turn-Table CCH support (`sidewinder-core`, `sidewinder-server`, `sidewinder-cli`):** Added additive `turnTable`, `sides`, and `region` fields on `POST /v1/profiles/prepare`, lock-free dynamic `Pool` hot-loading, safe two-phase 16-slice eviction, isolated `.w` and `.tt` `SCHED_IDLE` worker lanes with RAII cross-lane memory/disk admission reservations, internal-only `customizer.<region>.turnTables` / `hierarchy.<region>.turnTables*` health fields, and `--customize-tt`, `--customize-tt-per-hour`, `--customize-tt-public-per-hour`, `--customize-tt-keep-free-gb`, `--customize-tt-frontal-mb`, `--customize-tt-auto-hits`, and `--customize-tt-public-auto-hits` CLI flags.
- **`/v1/detours` acceleration (`sidewinder-core`, `sidewinder-server`):** Added Turn-Table CCH bounded `one_to_many` / `many_to_one` detour queries and parallel hierarchy-pruned `forward_to` / `backward_from` fallback trees bounded by the leg limit, fixing mixed ends-only car stops.
- **Car private / `access=destination` enclave Turn-Table CCH routing (`sidewinder-core`):** Served car trips touching private or `access=destination` enclaves via Turn-Table CCH with certified enclave boundary expansion and full-path via-ban verification.
- **Core hierarchy & build speedups (`sidewinder-core`, `sidewinder-cli`):** Added cached `Graph::edge_area_hash`, exact deterministic `AtomicU64` best-cut cutoff in `order.rs`, and raised the default `OrderParams::leaf` from `64` to `256`.
- **Internal live diagnostics (`sidewinder-server`):** Added lock-free per-thread major page-fault telemetry (`getrusage(RUSAGE_THREAD)` on Linux) and separated route vs. matrix Turn-Table `Outcome` counters on internal `GET /v1/health` and `request telemetry:` logs (omitted on public and keyless health responses).
- Existing `SWMAP004`/`SWMAP005` graphs, `SWWGHT04`/`SWTTCH01` sidecars, and `SWTRNS04` timetables remain compatible; no rebuild required.

## [3.2.0]

**Car mode on `/v1/matrix`, `/v1/isochrone`, `/v1/detours`, and `/v1/profiles/prepare`; `avoidTolls` and `avoidFerries` modifiers; car custom preferences and `blank` profile; and `"car"` in `/v1/coverage`.**

- **Car mode on matrix, isochrone, detours, and profile preparation (`sidewinder-server`):** Enabled `mode: "car"` on `POST /v1/matrix`, `POST /v1/isochrone`, `POST /v1/detours`, and `POST /v1/profiles/prepare` alongside `/v1/route` and `/v1/snap` (still refused on `/v1/loop`, `/v1/sketch`, `/v1/annotate`, and `/v1/transit`). All car endpoints enforce the `driving` gate (`403 not_in_plan` with `feature: "driving"`, or `400 bad_request` when no plan offers driving), return `422 off_map` when the loaded graph lacks car ways, and share `admission.car` concurrency permits and the 16M settled-direction car work budget (`car::REQUEST_WORK`).
- **Car routing parity across matrix, isochrone, and detours (`sidewinder-core`, `sidewinder-server`):** Accumulated physical car turn and junction delays (`car_turn_seconds`) and enforced `car::Ends` private-access admission in `Tree`, isochrone sampling, matrix (routing targets in unrelated private areas per pair with backward shut-in parity), and detours; fixed car via-way turn-ban state lookup (`ViaTables::states` / `predecessors`); set car `top_speed` to `car::MAX_KMH` (`150 km/h`) for matrix reach pruning; routed `fewer-turns` per pair in `/v1/matrix` and scaled its turn penalty by band horizon in `/v1/isochrone`; added the car isochrone contour shape (`120 m` grid, `300 m` buffer, `60 m` simplification tolerance, 5-hectare hole fill, up to 2,000 vertices); enforced the 100 km leg cap (`400 too_far`) on `/v1/detours` when no car hierarchy is loaded; and preserved Turn-Table RPHAST acceleration for plain `fastest` car matrices.
- **Driving modifiers (`avoidTolls`, `avoidFerries`), car custom `preferences`, and `car-blank`:** Added car-only `avoidTolls` and `avoidFerries` modifiers (20× soft cost penalty on OSM toll ways and car ferries without banning toll-only bridges or ferry-only islands, preserving realistic driving durations), the `blank` (`car-blank`) starting profile, and 11 car preferences (`motorways`, `trunks`, `primary`, `secondary`, `tertiary`, `residential`, `service`, `tolls`, `ferries`, `turns`, `detour`) with certified lowering bounds and strict cross-mode validation. `GET /v1/health` `modes.car` now advertises `profiles` (including `blank`), `preferences`, per-profile `takes`, and `renamed: {}`.
- **Car profile IDs and `/v1/coverage`:** Hashed car profile IDs under `"car"` (existing bike and walk `p2-` IDs are unchanged), and updated `GET /v1/coverage` `routing.profiles` to return `["bike", "foot", "car"]` whenever the caller's grant permits driving and the loaded graph carries car ways (otherwise `["bike", "foot"]`).
- **CORS preflight & demo fixes:** Restricted CORS preflight and `/v1/health` `Origin` reflection to allowed schemes (`http`, `https`, and `capacitor`/`ionic` on `localhost`) with consistent `Vary: Origin`, aligned `README.md` and `examples/maplibre.html` with live `/v1/route` crossing/infra fields, and enforced `docs/openapi.yaml` version parity in contract tests.
- Existing `SWMAP004`/`SWMAP005` graphs, `SWWGHT04`/`SWTTCH01` sidecars (bit-for-bit unchanged profile hashes for default toll/ferry priorities), and `SWTRNS04` timetables remain compatible; no rebuild required.

## [3.1.3]

**Walk admissibility and NaN fixes, atomic graph/sidecar writers, server concurrency hardening, exact transit FIFO, and OpenAPI v1 contract tests.**

- **Core routing & geometry (`sidewinder-core`):** Fixed the walk profile lowering bound when `sidewalk` and unmarked `crossing` flags co-occur, guarded zero-length `sketch::sections` segments against `NaN`, and deduplicated snapper box-tree traversal.
- **Atomic binary writers (`StagedFile`, `write_atomic`):** Routed graph, area, and all hierarchy, weights, reuse, and turn-table writers through `StagedFile` / `write_atomic`, adding duplicate and NUL-byte section name validation so updates never leave partial files or truncate active memory-mapped files.
- **Container memory & usage accounting (`sidewinder-server`):** Walked `cgroup v2` ancestor `memory.max` limits when the root cgroup file is absent (supporting both bare-metal Linux and private-cgroupns containers), serialized managed `usage::Meter` migration and merged duplicate shard flushes, and preserved recorded work metrics across `Ticket::relabel`.
- **Server concurrency & customizer safety:** Made `ClientKeys::identify` single-lock atomic across concurrent key removals and deferred `Cache::make` LRU eviction until write time while retaining promoted internal jobs on defer expiry.
- **HTTP API & OpenAPI v1 alignment:** Updated `docs/openapi.yaml` to match v1 wire schemas with live contract tests, preferred audience-visible owning regions on transit endpoints without shadowing public feeds, enforced street capability gates and read-only LRU peeks on `POST /v1/profiles/prepare`, emitted `Cache-Control: private, no-cache` and `Vary: Authorization` on `GET /v1/health`, and tightened unknown-field rejection and sanitization.
- **Transit & OSM build (`sidewinder-transit`, `sidewinder-build`):** Replaced the 64-trip overtaking scan window with exact `prefix_max` FIFO enforcement, rejected non-finite or out-of-range WGS84 GTFS coordinates, and eliminated per-way allocations during cycleway tag parsing.
- **Input & bounds hardening:** Saturated `grade_of_score`, added checked overflow handling in `parse_duration`, clamped polar latitude scaling in `near_busy`, deduplicated `car_exits`, validated WGS84 node coordinate bounds, capped timetable `n_stops`, and validated feed `id` values in transit ledgers.
- Existing `SWMAP004`/`SWMAP005` graphs, sidecars, and `SWTRNS04` timetables remain compatible; no rebuild required.

## [3.1.2]

**Opt-in `SWMAP005` hot/cold graph layout, Turn-Table CCH, RPHAST `/v1/matrix`, universal distance hierarchies, slim route responses, and dual-licensing.**

- **Opt-in `SWMAP005` hot/cold graph layout (`--format 5`, `sidewinder upgrade`):** Split hot routing arrays (`HotEdge`, `Climb8`, `HotWay`) from cold string/metadata sections (`ColdWay`) to cut search page faults while keeping `SWMAP004` as the default format.
- **Turn-Table CCH (`SWTTCH01` `.tt` sidecars):** Added node-level turn-table customizable contraction hierarchies with lazy continental loading and witness-pinned customization for exact turn-aware queries.
- **RPHAST / CCH-accelerated `POST /v1/matrix`:** Added turn-aware RPHAST one-to-many and many-to-many matrix routing on `SWTTCH01` with worker-aware dispatch and headroom reservation for primary route queries.
- **Stripped serving hierarchies (`--no-down`) & physical-distance sidecar (`SWDIST01`):** Added `--no-down` serving hierarchies omitting downward topology and a universal symmetric physical-distance CCH sidecar (`.hier.dist`) for custom profiles and detour bounds.
- **On-demand customizer promotion:** Allowed gated public keys (`Capability::CUSTOMIZE`, `--customize-public-hits`) to trigger isolated on-demand profile customization without affecting internal workloads.
- **Slim `POST /v1/route` response options:** Added `geometry: "polyline"` (and `"polyline6"`), along with `steps`, `classes`, `infra`, and `crossings` omission toggles, plus faster direct interior geometry assembly.
- **RAPTOR memory & search efficiency:** Halved RAPTOR workspace memory with a unified single-state pass and flattened round rides, and improved heap/page-cache efficiency across point searches and `/v1/isochrone`.
- **Licensing:** Adopted `AGPL-3.0-only` + commercial dual-licensing (`LICENSE`, `LICENSE-COMMERCIAL.md`).

## [3.1.1]

**UTC-midnight transit departures, rail-hub share shortlisting, 45-minute standalone share rides, and clean zero-distance transfers.**

- **UTC-midnight departure search (`Timetable::earliest`, `GET /v1/transit/board`):** `earliest()` now checks `today + 1` whenever no earlier departure exists before the next UTC midnight (or when a trip starting on `today` departs stop `i` after UTC midnight and could be beaten by a trip starting on `today + 1`). Station boards cap their lookahead at 24 hours (`BOARD_HORIZON_S`) so the wider UTC-midnight scan stays consistent across every hour of the day. Fixes missed evening commuter-rail and bus departures and station boards across western-hemisphere time zones right before `00:00 UTC`.
- **Transit + share dock shortlisting (`POST /v1/journey`):** Dock-to-stop pre-ranking now filters stops to the caller's requested `take` modes and visible audience routes, preserves the fastest dock per distinct reachable rail/ferry station (heavy rail and ferries ahead of urban metro/tram, within five-minute crow-fly walking range), and spreads remaining slots across latitude-scaled ~300 m cells (up to two docks per cell) so dense clusters near an endpoint no longer starve major rail hubs further out in the 20-minute bike radius.
- **Standalone share-bike ride cap (`POST /v1/journey`):** Raised the standalone share-bike riding bound from 30 minutes to 45 minutes (excluding unlocking and docking), matching standard docked bike-share ride windows, and aligned the standalone share `SeedTree` work allowance (`1_000_000` settled directions) with `WIDEN_UNTIL` so dense-city 35–45 minute rides do not exhaust early.
- **Zero-distance routed station transfers (`POST /v1/transit`):** Routed footpaths whose street search resolves to `< 0.01 m` now emit empty `steps`, two-point stop-to-stop geometry, and straight-line stop distance (matching non-routed transfers) instead of dummy `continue` / `arrive` turns, while preserving routed detours on grade-separated links.
- No graph or timetable rebuild required.

## [3.1.0]

**`GET /v1/coverage` endpoint and two-audience transit coverage tables.**

- **New endpoint `GET /v1/coverage`:** keyed, unmetered, worker-free coverage lookup supporting point queries (`?at=lng,lat`), world summaries (no query), and single-region views (`?region=<name>`), with optional `?rows=1` for 0.1° transit coverage cells. Responses return `Cache-Control: private, max-age=300` and `Vary: Authorization`, list `routing.profiles` as `["bike", "foot"]`, filter transit availability, `validUntil`, `feeds`, and `rows` by caller access, and splice blocks from mounted endpoint families (`Family::coverage_point` and `Family::coverage_regions`).
- **Two-audience transit tables:** timetable load computes internal and public 7-day served-stop coverage grids, feed lists, and `validUntil` dates in a single pass using the same coverage helper as timetable builds (no timetable format change or rebuild required).
- **Audience-filtered `validUntil` on `GET /v1/transit/sources`:** `validUntil` now reflects only the feeds visible to the caller's key (`null` when no visible feed sets `validTo`).
- Routing, transit trip planning, and `/v1/health` answers are unchanged from `3.0.1`. No graph or timetable rebuild required.

## [3.0.1]

**Base OpenStreetMap and Copernicus DEM attribution on `POST /v1/transit`.**

- `POST /v1/transit` answers now include the base OpenStreetMap credit (`source: "osm"`) — and the Copernicus DEM credit (`source: "copernicus-dem"`) when the map was built with elevation — before the ridden timetable feed credits (`source: "transit:<feed>"`), matching `/v1/route`, `/v1/loop`, `/v1/sketch`, and `/v1/journey`.
- `POST /v1/journey` transit+share responses deduplicate base map and feed credits cleanly when appending a plain transit fallback option.
- Timetable-only endpoints (`GET /v1/transit/board`, `POST /v1/transit/last-departure`) continue to credit only timetable feeds (and return `[]` when empty), and `422 no_transit` responses remain unchanged.
- Routes, options, times, and legs are unchanged from `3.0.0`. No map or timetable rebuild required.

## [3.0.0]

**Clean v4 binary format (`.swmap`), self-hosting CLI tools, and API/security hardening.**

- **Breaking binary format cut (v4):** Standardized all map and sidecar formats on version 4 magics (`SWMAP004`, `SWAREA04`, `SWHIER04`, `SWTRNS04`, `SWPLAC04`) and the `.swmap` map file extension. Maps carry a 16-byte SHA-256 `graph_id` in `meta`, and sidecars bind to it directly, eliminating legacy magic fallback paths and `.alt` landmarks. Existing maps, areas, hierarchies, and timetables must be rebuilt with `3.0.0`.
- **Safe zero-copy binary loading:** Replaced unsafe `transmute`/unchecked slice casting with `bytemuck`-checked aligned mmap loading and strict section bounds validation across `sidewinder-core` and `sidewinder-transit`.
- **HTTP server hardening:** Public and keyless `GET /v1/health` probes now default to a compact payload omitting per-cell `coverage.rows` (pass `?coverage=1` or `?coverage=true` to opt in; authenticated internal keys continue to receive coverage rows by default unless `?coverage=0` or `?coverage=false` is passed). Tightened `Origin` validation, removed legacy profile/section aliases, and added a `KeySource` trait for pluggable client key stores.
- **Self-hosting toolkit:** Added `sidewinder fetch-dem` (pure-Rust Copernicus GLO-30/GLO-90 GeoTIFF downloader) and `sidewinder extract-places` (pure-Rust OSM POI extractor for `--place-list`), plus `docs/openapi.yaml` (OpenAPI 3.1), `Dockerfile`, `docker-compose.yml`, `contrib/sidewinder.service`, `scripts/build-region.sh`, and a clean-room `bench/` harness.
- **CLI ergonomics:** Added `--version` to `sidewinder` and `sidewinder-tools`, enabled negative coordinates without `=` (`--from -90.24,38.60`), validated `--dem` directories before PBF parsing, gated `sidewinder-tools` behind `--features tools`, and standardized CLI `route` output on metric units.
- **Build & transit improvements:** Hardened GTFS date/ZIP parsing, deterministic build provenance, and cross-platform atomic temp-file writes.

## [2.1.0]

**Browser keys with CORS and overnight-break last departures.**

- API keys in `clients.json` can now declare `allowed_origins` for browser use: matched cross-origin requests receive CORS headers (`Access-Control-Allow-Origin`, `Access-Control-Expose-Headers: Retry-After`, `Vary: Origin`) and `OPTIONS` preflight answers `204` on `/v1/*`. Server keys never receive CORS headers, and mismatched or missing `Origin` on a browser key returns `403 origin_not_allowed` before limits or body reads.
- `POST /v1/transit/last-departure` walks overnight departures forward from local midnight in steps of at most two elapsed hours and stops at the first break over two hours instead of claiming early-morning commuter trips past the break, and tightens multi-ride arrival times with a forward pass.
- Routes, loops, walks, and server keys answer identically to `2.0.1`. No map or timetable rebuild required.

## [2.0.1]

**Primary category ordering for filtered place sources.**

- When a place source filters by `tags`, places whose own category or a signal tag matched are ranked ahead of places that matched only through secondary categories, and rows carry `matchedBy` (`"category"`, `"signal"`, or `"extra"`).
- Routing answers are unchanged from `2.0.0`. No map rebuild required.

## [2.0.0]

**Unified tag vocabulary for places (`passPlaces`, `--place-list`, landmark cues).**

- Replaced legacy `interests`, `minDetourScore`, `minQuality`, and `chains` filters with a unified `filter` object (`tags`, `excludeTags`, `minQuality`, `minProminence`, `minSightseeing`, `minOffbeat`) and four scores (`quality`, `prominence`, `sightseeing`, `offbeat`).
- Default `passPlaces` filter is `{"tags": ["sight", "offbeat"]}` (or every place among `only` when supplied); chain places are no longer dropped unless `excludeTags` includes `"chain"`.
- Place rows and `--place-list` GeoJSON features use `category`, `categoryLabel`, `tags`, `sightseeing`, and `offbeat` in place of `kind`, `cat`, `catLabel`, `cats`, `interests`, and `detourScore`; turn `landmark` cues use `category` and `categoryLabel`.
- Breaking change for `passPlaces`, `--place-list` files, and landmark cues; routes, loops, and turn steps without them are unchanged.

## [1.7.1]

**Cleaner crosswalk ends and dense-street landmark cues.**

- Trips starting or ending where a crosswalk meets a short path are no longer announced as crossing that street.
- With `cues: ["landmark"]`, a turn's landmark is suppressed when a same-name place was already passed earlier on a dense street.
- Routes, distances, and durations are unchanged.

## [1.7.0]

**Sharper `passPlaces` selection on routes and loops.**

- Added `passPlaces.only` (up to 100 place IDs) to plan strictly past specific places without applying default sightseeing/quality floors.
- Places already within `within` metres of a trip's start, stop, or finish are excluded from detour planning and `max` caps while still reported as passed.
- Improved loop retry diversity, added a bounded busy-street approach allowance for places situated along busy corridors (`busyGuard: false` still disables the guard), and varied subset/direction choices across seeds on small pools.

## [1.6.0]

**Ordinal and corner-landmark turn cues.**

- Added `cues` (`["ordinal", "landmark"]`) to `/v1/route`, `/v1/loop`, and `/v1/sketch` so turns onto unnamed streets report opening counts ("Take the 2nd left") and corner landmarks ("Turn left at ...").
- Eliminated zero-length phantom start/end/U-turn steps when trips begin, stop, or end directly on a junction.
- Added `meta.detourCapSkipped: true` when a detour cap exhausts its search budget.
- Made `/v1/matrix` return `400` on unreadable coordinates (readable off-map points remain `null`).
- Enabled background custom-profile weight preparation via `/v1/profiles/prepare` regardless of preference distance.

## [1.5.0]

**Reduced grid zigzagging in Explore by bike.**

- Added a 6 s turn cost and mild busy-street penalty (`0.8`) to bike `explore`, cutting unnecessary back-and-forth turns across street grids by ~26–32% while preserving park, path, and quiet-street affinity.
- Bike `explore` now accepts the `turns` preference.

## [1.1.1]

**Unified `attribution` format across all endpoints.**

- Standardized every `attribution` entry to `{source, credit, licence}` plus optional `url`, `licenceUrl`, `notice`, and `updatedAt`.
- Transit endpoints credit only feeds actually ridden in returned options; duplicate identical credits are deduplicated across map and place sources.

## [1.1.0]

**Passing places worth seeing (`passPlaces`).**

- Added `passPlaces` on `POST /v1/route` to detour within a time budget past places supplied by `--place-list` or a custom `PlaceSource`.
- Added `place` ID support on pass-by waypoints to match against polygon outlines.

## [1.0.0]

**Unified `/v1` API.**

- Consolidated all routing, snapping, loops, sketches, annotations, detours, matrices, isochrones, transit, journeys, and profile preparation under `/v1` with strict unknown-field validation (`400 bad_request`).
- Standardized response schema: `meta`, GeoJSON `geometry`, `duration` (seconds), step `maneuver`, `/v1/matrix`, and `/v1/profiles/prepare`.
