# Architecture

How the engine works: how an OpenStreetMap extract becomes a map, how a route is chosen on it, and how the server answers. [API.md](API.md) has every endpoint's contract, TAGS.md every tag read, and [FILES.md](FILES.md) the files.

## The shape of it

```
an OSM extract ───┐
elevation tiles ──┴─► sidewinder build ──► <map>.byway
                      sidewinder areas ──► <map>.byway.areas      (parks, busy corridors, vibrant blocks)
                      sidewinder landmarks ► <map>.byway.alt      (long trips' estimates)
                      sidewinder hierarchy ► <map>.byway.hier...  (long trips, fast)
GTFS feeds ─────────► sidewinder transit build ► <map>.byway.transit
                                                     │
                                                     ▼
                                     sidewinder serve ──► /v1/route, /v1/transit, ...
```

One binary, `sidewinder`, builds the maps and serves the API. A map is one file of flat arrays, memory-mapped: loading is instant, and the server holds only the pages its trips touch. A server can load several maps, one per region.

## The code

| Crate | What it does |
|---|---|
| `crates/osm` (`sidewinder-osm`) | Reading extracts: one fast PBF reader (positioned reads, inflating on every core, the protobuf read in place, each kind's blocks found by binary search), a node location index, and an area assembler (closed ways and multipolygons into polygons) |
| `crates/core` (`sidewinder-core`) | The map's format, the models and their costs, the searches (route, reach, isochrones, loops, sketches), landmarks, the long-trip hierarchy, snapping, crossings and turn instructions |
| `crates/build` (`sidewinder-build`) | Reads OSM (`osm.rs`) and its tags (`tags.rs`), country rules (`countries.rs`), elevation (`dem.rs`), walks' map areas (`map_areas.rs`), and writes the map (`build.rs`) |
| `crates/transit` (`sidewinder-transit`) | GTFS feeds, the timetable file, linking stops to the map, the RAPTOR search |
| `crates/server` (`sidewinder-server`) | The HTTP framework and the engine's endpoints: admission (keys and client plans through the `Keys` trait, usage, the queues and pools), errors, health, endpoint families (the extension point other crates mount endpoints through), the place source, choosing a region per leg, journeys |
| `crates/cli` (`sidewinder`, `sidewinder-tools`) | The command, as a library and a binary: `build`, `areas`, `landmarks`, `hierarchy`, `serve`, `transit`, `route`, `route-trips`, `clients` and the rest, one module each in `src/commands/`. The library exports them as `commands::Command`, and `serve` as `serve::Args`, `serve::app` and `serve::run`, so a binary that adds commands or endpoints of its own builds on them rather than forking them. The diagnostics are a second binary, `sidewinder-tools` |

Each crate depends only on those above it in the table, and the server needs nothing from outside this workspace.

## The map

**What's in it.** Junctions and the stretches of way between them. Every way end, signal, crossing, barrier and stop sign is a junction, so a route knows what it passes. Then:
- **per way:** class, name and ref; surface and smoothness; posted speed each way; lanes; access and one-ways for bikes, walkers and cars; bike facilities and their direction; the route networks it's on; how busy it is; tunnel, bridge, sidewalk and crossing tags;
- **per stretch:** length, climbing up and down, average and steepest slope, and the bearing at both ends;
- **per point:** elevation, for the hills chart.

Every OpenStreetMap tag read, with its default and its limits, is in TAGS.md. Ways are numbered along a Hilbert curve, so a city's ways sit together on disk and a cold city's first trip reads a few megabytes, not hundreds. The file has named sections and a format version: a newer section an older binary doesn't know is skipped, and an old format is refused, not misread.

**Country rules.** Borders are compiled into the binary, so a way gets the same country whichever region's map it's in. Left-hand traffic and national defaults for speeds and access come from them (TAGS.md, "Country lookup and defaults").

**Elevation.** Copernicus DEM tiles, GLO-30 (30 m) or GLO-90 (90 m), one per 1° square, read from a directory (`build --dem`). It's a surface model (roofs, trees), so it's lowered toward the ground before use. `sidewinder elevation-cells` lists the squares a map needs, and `elevation-holes` fails when streets were left without heights.

**Beside the map,** each in its own file next to it ([FILES.md](FILES.md)):
- `.areas`: walks' and Explore's map areas (busy corridors, parks, vibrant blocks, and the sights a stretch passes), and names for unnamed sidewalks and crosswalks. Built by `sidewinder areas` from the extract. Given an "areas places" file (FILES.md), Explore's vibrant blocks count the places in it and the sights in it come in; without one, they're counted from the extract's own shops and cafés.
- `.alt`: the landmarks for long trips (below), built after the areas, since Explore's costs depend on them.
- `.hier` and `.hier.<hash>`: the long-trip hierarchy and a weights file for each profile built for it (below).
- `.transit`: a timetable, linked to the map it serves.

## How a route is chosen

**Profiles.** A request names a mode (bike, walk or car) and a profile of it; each built-in profile is a model, a set of `cost::Params` (`crates/core/src/cost.rs`, `Params::builtin`).

| Mode | Profile | Model | In short |
|---|---|---|---|
| bike | Safer (the default) | `safer` | Quiet streets and bike paths, busy streets avoided, busy crossings priced and lights preferred |
| bike | Direct | `direct` | A strong pull to the shortest line, with a small price on turns |
| bike | Explore | `explore` | Drawn to parks, vibrant blocks and places worth seeing |
| bike | Scofflaw | `scofflaw` | A courier's liberties, each listed in the answer |
| walk | Chill | `walk-chill` | Off busy streets, and on one side of them; crossing one without a light costs most |
| walk | Direct | `walk-direct` | The direct walk, paying to cross busy streets without a light |
| walk | Explore | `walk-explore` | Parks and vibrant streets |
| car | Fastest, No highways, Fewer turns | `car`, `car-no-highways`, `car-fewer-turns` | Drives, for the places a bike or a walk can't reach; a server offers them only to keys whose plan drives |

**Custom profiles.** A client builds on a mode: from **blank** (`bike-blank`, `walk-blank`: no opinions, only the mode's physics) or from a built-in as a template, then sets **preferences**, the dials a profile is made of (road types, paths, steps, parks, vibrant, sights, busy streets, crossings, turns, detour and more; up is always more of that family in the route). Each is a multiplier from 0.2 to 5 on what the start already charges. The route answers with a `profile` echo: the start, the preferences, an id, and an `estimate` that says how fast a long leg will be ([API.md](API.md), "Long trips and `estimate`").

**The cost of a stretch** has GraphHopper's form, seconds ÷ priority + metres × distance influence ÷ 1000, with GraphHopper 11.1's bike and foot profiles, ported, underneath (the NOTICE has which parts). On top, what Sidewinder adds:
- turns, with a left across busy traffic counted most;
- crossing a busy or moderate street, less at a light;
- riding along a busy street, graded by how busy;
- missing tags read as unknown, not as a fast or one-lane road;
- on foot, sides: a walk keeps to one side of a moderate or busy street and pays to cross it.

**Modifiers** change the model for one request: new rider, cargo (steps, width, rough ground), hills (avoid, any, seek), step-free, alleys, heads-ups (`avoid`: places to steer clear of or block), and private streets usable at a trip's own ends. [API.md](API.md) has each one.

**Weights are worked out as the search goes** (`serve --lazy-weights`), not kept per model for the whole map: a few milliseconds a trip, against gigabytes held and seconds at start-up on a large map.

**The search** is A\* over directions of stretches, not junctions, so a turn can cost something and turn restrictions (including via-ways) apply. Its estimate of the cost still to go never overestimates, so the route found is the cheapest the model knows, except where a bounded allowance buys a much smaller search on long legs without a hierarchy (below). A search stops at 8 million settled directions, and a leg's searches share 64 million; past that the answer is `search_exhausted`.

**Pass-by points:** a waypoint a route goes past, within so many metres, instead of to. A leg with some is the same search over (direction, how many points passed so far), so it keeps its turns and gets no step for them; each stage's estimate is the greater of the leg's own and one through the points left. A point the route can't pass without turning back, or that costs more than the client allows, is dropped and said so.

**Passing places worth seeing:** `passPlaces` on a route plans it as asked, takes the places along it from the server's place source, prices the best few each with a pass-by search past it, picks the set worth most for its time within a budget, and plans past them as pass-by points (`crates/server/src/pass_places.rs`). On a loop, the places come from around its start, a heading's set is the best few near the triangle a loop on that heading starts from, the seed picks the set, and the loop is planned on its heading with the places as pass-by points on its legs, keeping the loop's own length (`pass_places/on_loops.rs`, `core::loops::plan_past`). The place source is an interface (`PlaceSource`); the engine's own is a GeoJSON file (`serve --place-list`, [API.md](API.md), "A places file").

**Stops given by ref:** a route's stop may be `{"ref": id}`. The handler asks the server's ref source (`RefSource`, `crates/server/src/refs.rs`) what the id names (its point, its street, a label), checks the source's gate with the request's others, and makes the stop the point where a trip to it ends under the route's own model, on the leg's map (`Map::trip_end`, its street preferred); the route then plans points as ever, and the answer's `refs` says where each resolved. The engine reads no ids itself: its own source is the places file, and a geocoder built on the engine adds its own.

### Long trips: the hierarchy and landmarks

A search that starts at one end and fans out in every direction would visit most of a continent before it reached a city 500 km away. What keeps it narrow is an estimate of the cost still to go from each junction: the more truthful the estimate, the straighter the search runs down the route. The straight line is a weak estimate in a big metro (it doesn't know where the rivers and the motorways are), so two better ones are built from the map. The **hierarchy** is the one long trips use; **landmarks** are the earlier one and the fallback.

**The hierarchy, in a paragraph.** Once per map, the junctions are ranked by cutting the map in two along its thinnest line, again and again, so the few junctions a cut passes through (a river's bridges, a mountain pass) outrank everything on either side, and the roads are summarised as shortcuts from each junction up to the higher-ranked ones. That ranking doesn't depend on any profile. For each profile built for it, the shortcuts are then priced with that profile's own cost of every stretch, once. With both, the cost of the cheapest way from any junction to the destination takes a few lookups, however far it is. The search doesn't take its route from the hierarchy: its A\* only uses it as the estimate of what's left, and then runs as it always has, with its turns, restrictions, sides, heads-ups and instructions. The estimate never overestimates, so the route is the cheapest the profile knows, and it's so close that a 500 km leg settles a few hundred thousand directions, not millions.

- **The order** (`<map>.hier`, `core/src/hierarchy/order.rs`): nested dissection of the junction graph by inertial flow, deterministic (the same on any number of threads), about four arcs a junction. Built once per map by `sidewinder hierarchy`, shared by every mode and profile.
- **Customization** (`hierarchy/customize.rs`): each profile's own stretch costs, worked out over the order in parallel and rounded down to whole numbers (u16), which keeps the bound a lower bound. By bike, each direction's least turn out of its far end is added. `sidewinder hierarchy --customize safer,direct,explore,walk-direct` makes the weights.
- **The weights files** (`<map>.hier.<16 hex digits>`, `hierarchy/weights.rs`): one per profile, named by a hash of the profile's parameters, about a tenth of the map's size each. Each is checked against its map and refused, with the reason in the log, if it doesn't match.
- **Bounds for settings and custom profiles** (`cost::bound`). A rider's settings and a custom profile's preferences can make a stretch cheaper than the profile that was customized. `cost::lowering` works out the most a cost can fall (λ); the estimate is then the nearest customized profile's divided by λ. It's still a lower bound, and within about 3 it stays fast (`estimate: shared`).
- **The customizer** (`server/src/customizer.rs`, `serve --customize REGION=N`): a custom profile far from every customized one can have its own weights file made in the background, one at a time on a low-priority pool, when one of its long legs asks or a client calls `POST /v1/profiles/prepare`. Until it's made the leg answers on the shared estimate.

**Landmarks** (`<map>.alt`, `sidewinder landmarks`): from a few junctions the cost to and from every junction is worked out once per model, and the triangle inequality turns those into a lower bound for any trip. Safer's are regional (800 km tiles, eight landmarks each, turn costs counted), with a bounded 1% allowance on legs over 25 km; Direct has a continental set (5% allowance), Explore another. Trips under 25 km are searched exactly in every model. Every set is stamped with its map, its areas and the version of the weight code, and a set that doesn't match is refused. They're also what tells the server private streets were opened at a trip's ends for this map, which is why the quickstart runs them even on a small map.

**The work limits.** A leg of 25 km or more with no close estimate may settle 16 million directions a search, rather than 8. The car keeps its own budget and a 100 km leg cap.

### Snapping, regions and instructions

- **Snapping:** a point goes to the nearest stretch the rider can use, within 500 m: never a motorway, a trunk road or a tunnel, and never an island of under 200 usable stretches.
- **Regions:** a server with several maps picks one per leg: the region whose own area holds the start and whose map has the end, or else the one holding the end with the start in its map (`build --region` and `--area` name a map's region and its own area).
- **Turn instructions** follow GraphHopper's rules, ported (`instructions.rs`): its signs, when a junction needs an instruction, roundabouts with exits, U-turns. Unnamed sidewalks and crosswalks take the names of their streets, and crossing a divided road is one step.
- **Turn cues**, asked for with `cues`: which opening a turn is on its side, counted from the junctions' arms where the count is sure (`core/src/cues.rs`), and the place at its corner, from one read of the place source along the route (`server/src/cues.rs`).
- **What comes with a route:** the line with heights, steps, road classes and how busy each stretch is, bike facilities along it, and each busy crossing (with or without a light, and the crossed street's class, lanes and speed).

## Transit and bike share

**Transit.** Feeds are listed in a ledger, with their licences and quirks; `sidewinder transit build` reads them into a timetable for a region and links its stops to the map. A trip is one search out from the start and one into the finish, in the rider's own profile and settings, giving the real time to every stop in reach; RAPTOR then finds the rides between, one more ride per round. Bikes ride only on trips that take them.

**Bike share and journeys.** `POST /v1/journey` plans a share-bike trip alone or with transit. It chains three searches per end: walk to the docks, ride from all of them at once on the rider's profile at a share bike's pace, walk on from the drop-off docks. Docks come from a regional JSON file (`serve --share`), snapped to the map when the server loads it.

## The server

`sidewinder serve` answers the API ([API.md](API.md)). Beside `POST /v1/route`: `/v1/snap`, `/v1/loop` (a round trip of a given length), `/v1/sketch` (a drawn line fitted to streets), `/v1/annotate` (infra and crossings for any line), `/v1/detours` (what each candidate stop adds), `/v1/matrix` and `/v1/isochrone`, `/v1/journey`, the transit endpoints, `/v1/profiles/prepare`, and `GET /v1/health`. The paths are named in `crates/server/src/paths.rs`, and a test checks that API.md names each one.

- **Keys:** with `SIDEWINDER_API_KEYS` set, every POST needs one. A client store (`serve --clients`, `sidewinder clients`) holds hashed keys with per-client plans (rate, daily quota, concurrency) and daily usage counts.
- **Load:** one search per hardware thread (`--workers`); a request that waits more than 5 s answers 503 `busy`.
- **Privacy:** the log has a line a request with the mode and profile, the point count, how it ended and the time, never a point.
- **The version** in every answer goes up whenever a change alters answers on the same map, so a client can cache by it and each map's `builtAt`.

**Extending it.** A binary built on the engine adds to the server rather than forking it: more endpoint families mount through `family.rs` and share admission, errors and health; another admission (tiers, monthly limits, feature gates) implements the `Keys` trait; another place source implements `PlaceSource`, and a source of stops' refs `RefSource`; and the command's subcommands are a library to flatten beside its own.

### Server crate layout

`crates/server/src`: `lib.rs` is the composition layer: the `App` and its builders, the router (the engine's endpoints, then each mounted family's), `serve` and its upkeep tasks, and what every endpoint shares (`Problem` and the riders' words for errors, the body and queue limits, reading a request).

| Module | What it holds |
|---|---|
| `admission.rs` | Who may ask and when: keys and plans, usage metering, the admission queue and upload deadline, and `run`, which runs a request on a search thread within the limits |
| `map.rs` | One region's map: the graph, its snapping and crossing indexes, its models and their estimates (hierarchy, landmarks), and the searches every endpoint runs on it |
| `shape.rs` | A route's answer: the legs joined and simplified, steps, classes, infra, crossings and liberties |
| `street.rs`, `profiles.rs`, `avoid.rs`, `walk_tuning.rs` | The street choice (mode, profile, preferences, modifiers), custom profiles and their long-trip weights, avoid areas, fixed walking parameters for experiments |
| `route.rs` | `POST /v1/route`, with `pass_by.rs` (pass-by points), `pass_places.rs` (places passed), `ramps.rs` and `parks.rs` (the answer's extras) |
| `snap.rs`, `loops.rs`, `sketch.rs`, `detours.rs`, `matrix.rs`, `annotate.rs`, `isochrone.rs`, `health.rs` | One endpoint each: its request, checks, handler and answer |
| `family.rs`, `place_source.rs`, `place_list.rs` | Endpoint families; `PlaceSource`, what a route reads of places; `PlaceList`, the engine's own place source, a GeoJSON file |
| `trip_end.rs` | Where a trip in a mode ends near a point (`App::trip_end`): the point a route would stop at, with a street preferred within its reach (a geocoder's address on its own street, not the alley behind); on the family surface. `Map::trip_end` takes a leg's map |
| `refs.rs` | Stops given by `ref` on a route: `RefSource`, where an id is looked up (on the family surface; `PlaceList` is one), and the handler's step that makes each the point its trip ends at |
| `transit/`, `journey/` | The transit endpoints (trips, boards, sources, last departure) and journeys (share alone, or with transit) |
| `share.rs`, `clients.rs`, `usage.rs`, `customizer.rs` | What the server holds beside its maps: share docks, client keys and plans, usage counts, the customizer |

Each endpoint module gives the router one handler, declared with its path, queue and gate. A new endpoint is its path in `paths.rs`, its module, and one line in the router. Search stays below the crate, in `sidewinder-core`.
