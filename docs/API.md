# API

Sidewinder serves one HTTP API under `/v1` for bike, walk, public transit, and car routing. Every routing endpoint shares the same street-choice fields (**`mode`**, **`profile`**, **`preferences`**, **`modifiers`**) and response envelope (`meta`, `attribution`, `profile`, and GeoJSON `geometry`). A machine-readable OpenAPI 3.1 schema lives in [openapi.yaml](openapi.yaml), and release history is in [CHANGELOG.md](../CHANGELOG.md).

**Versions.** `/v1` is the API stability boundary and remains compatible for clients following this document. `version` in `/v1/health`, `engine.version` in `/v1/coverage`, and every response's `meta.version` is the engine version (`3.3.0`); it bumps whenever a change alters answers on the same graph, so caches keyed on `(version, maps[].builtAt)` never serve stale routes. Additive changes (new response fields, optional request fields, or new endpoints) do not change `/v1`.

## The basics

- JSON in and out. POST bodies are JSON, sent as `Content-Type: application/json` (other types answer 400 `bad_request`), and at most 1 MB. Points are `[lng, lat]`; a line is a list of them.
- Distances are metres, times seconds, elevations metres. A span of seconds is called a `duration` everywhere.
- **Every request is read strictly.** A field an endpoint doesn't take, at the top or inside an object it takes (a heads-up, a waypoint, `preferences`, `modifiers`, a journey's `walk` or `bike`, along's `detours`), answers 400 `bad_request` naming it: "There's no field called vibe in a route request." Nothing is silently ignored. A preference or a modifier sent at the top is told where it goes.
- Where a trip starts is `from` and where it ends `to`; a line sent is `line`.
- **Keys:** when the server has keys, every POST and every keyed GET (`/v1/transit/board` and mounted extension GETs) need one, sent as `Authorization: Bearer <key>`. `/v1/health`, `/v1/coverage`, and `/v1/transit/sources` may also be called without a key for public metadata; passing a valid key returns that key's audience and plan (and enforces browser-key origins), while passing an invalid or revoked key to `/v1/coverage` or `/v1/transit/sources` returns 401 `unauthorized`. The server reads its keys from `SIDEWINDER_API_KEYS` (comma-separated). Without it, anyone can ask, which is how it runs on a laptop, with a loud startup warning. Empty comma-separated entries are ignored; a configured list with no nonempty keys is refused with a clear startup error, as are keys over 1,024 bytes. Multiple Authorization headers are refused with 401, even on a keyless server. Health statistics require a valid internal key; keyless serving does not expose them.
- **Client plans:** a server can also load `--clients clients.json`. Each key belongs to a client and a plan. New keys start with `sw_`; only their SHA-256 hashes are stored. Several keys for one client share its limits. Environment keys keep working alongside the store; a matching store entry takes precedence, including a revoked entry. Unknown and revoked keys return the same 401 `unauthorized`. Rotation and revocation take effect within five seconds without a restart.
- **Browser keys and CORS:** a key in `clients.json` (or from an admission extension) may list up to 10 `allowed_origins` (`sidewinder clients add-key --origin ...` / `set-origins`). A key with no allowed origins is a **server key**: it works with or without an `Origin` header and never receives `Access-Control-Allow-Origin`, so a web page cannot read responses made with it. A key with one or more allowed origins is a **browser key**: every request to a keyed endpoint must carry a single valid `Origin` header matching one of its entries, or it is refused with 403 `origin_not_allowed` (before endpoint gates, limits and body reading, with no `Access-Control-Allow-Origin`). `Origin` is authoritative rather than `Referer` because browsers always send `Origin` on cross-origin fetches and cannot suppress it with `Referrer-Policy`. Entries match exact origins (`https://example.com`, `https://app.example.com:8443`, `http://localhost:5173`, `http://127.0.0.1:8080`, `capacitor://localhost`, `ionic://localhost`) and two local-development port patterns (`http://localhost:*`, `http://127.0.0.1:*`, `https://<host>:*`, `http://private:*` / `https://private:*` for RFC 1918 IPv4 addresses on any port); no `*` or subdomain wildcards and no plain `http://` for public hosts. `OPTIONS` CORS preflight requests on mounted `/v1/*` routes answer `204` with `Access-Control-Allow-Origin`, `Access-Control-Allow-Methods: GET, POST, OPTIONS`, `Access-Control-Allow-Headers: Authorization, Content-Type`, `Access-Control-Max-Age: 86400` and `Vary: Origin` (never `Access-Control-Allow-Credentials`). Actual responses authenticated with a matching browser key — including 4xx, 429 and 5xx errors — carry `Access-Control-Allow-Origin`, `Access-Control-Expose-Headers: Retry-After` and `Vary: Origin`. Because browser keys sit in client-side code, origin checks stop unauthorized websites from embedding a key while rate and daily limits bound abuse; non-browser callers can forge `Origin`, so keep private keys server-side.
- **Plan limits:** authenticated POST endpoints and metered search GET endpoints (`/v1/transit/board`) are rate- and quota-limited. A client can have a requests-per-second token bucket, a daily UTC request quota and a concurrent-request cap. Null limits are unlimited. Exceeding any one returns 429 `rate_limited` and an integer `Retry-After` header: seconds to the next token, seconds to UTC midnight, or 1 for concurrency. Authentication comes first, then client limits, any pools an admission extension adds, global admission, and upload. Global overload still returns 503 `busy`. Every 429 and 503 `busy` is metered but does not spend the daily quota. Health GETs and unmetered metadata GETs (`/v1/coverage`, `/v1/transit/sources`) never consume limits or usage; only internal plans receive health's internal statistics.
- **Monthly limits:** a plan from an admission extension can also have a calendar-month quota (UTC), counted on the same requests as the daily one and reset at 00:00 UTC on the 1st. Past it, a plan either refuses, with 429 `monthly_limit` and `Retry-After` set to the seconds until 00:00 UTC on the 1st, or keeps answering and counts on. The month is checked before the day, so a refused request gets the later reset. A refusal doesn't spend the month. Keys in the client store and the environment never meet it.
- **Feature gates:** a plan from an admission extension can leave out features: an endpoint (isochrones, matrices, loops, sketches, annotate, detours, transit, or mounted extension endpoints) or something a request asks for (pass-by points, `passPlaces`, `preferences`, `modifiers`, a route leg of 25 km or more between two stops in a straight line, `transit` or `share` in a journey's `modes`). A request using one its plan leaves out answers 403 `not_in_plan`, with the feature's stable id in `feature` beside `code` and `message`. Where a request uses two, it names the first in that order. An endpoint's gate comes after the key and before the plan's limits, so its refusal spends no rate, daily or monthly count; a request's comes once its body is read, and gives the day's and month's count back. `preferences` and `modifiers` count as sent when present and not null. Routes and snaps with a built-in profile, and health, are never gated. Keys in the client store and the environment are never gated.
- **Size limits:** a plan from an admission extension can cap a size below the engine's own limit. One so far: `matrix_points`, the points per axis in one `/v1/matrix` request (`to.len()` for single-origin `from`/`to`, or `max(origins.len(), destinations.len())` for rectangular `origins`/`destinations`; the engine's own limit is 200 per axis and 2,500 pairs). Past it, the request answers 403 `plan_limit`, with the size's id in `limit` and the plan's most in `max` beside `code` and `message`: `{"code": "plan_limit", "message": "Your plan's matrix takes up to 25 points at a time.", "limit": "matrix_points", "max": 25}` (or `"Your plan's matrix takes up to 25 origins or destinations at a time."` for rectangular requests). It's checked once the body is read, before any search, and gives the day's and month's count back. Keys in the client store and the environment, and any key whose plan sets no cap, meet only the engine's own limit.
- **An unknown path** answers 404 `not_found`, "There's no such endpoint." (Every `/v2` path and the old reach path among them, since 1.0.0.)

### Errors

`{"code": "...", "message": "..."}` (a `not_in_plan` refusal adds `feature`; a `plan_limit` refusal adds `limit` and `max`; a `busy` refusal adds `reason`). The code is for the caller, one meaning a code; the message is worded for a rider.

| Status | Code | Means |
|---|---|---|
| 400 | `bad_request` | The request can't be planned as asked: a field missing, of the wrong type, out of range, or unknown; an unknown mode, profile, preference or modifier |
| 400 | `too_far` | Longer than the endpoint plans: detours' ends over 90 miles apart, a loop over its cap, a sketch over 150 km, a line to annotate or places along over 300 km, a drive's leg over 100 km on `/v1/route` or `/v1/detours` where its map can't search it |
| 401 | `unauthorized` | No key, a wrong one, or two Authorization headers |
| 403 | `origin_not_allowed` | A browser key was used without a matching `Origin` header (or with multiple or malformed `Origin` headers) |
| 403 | `not_in_plan` | The key's plan doesn't include a feature the request uses; `feature` is its id (`isochrone`, `pass_by`, ...). Retrying won't help |
| 403 | `plan_limit` | The request asks for more of a size than the key's plan allows; `limit` is the size's id (`matrix_points`), `max` the plan's most. Retrying won't help; a smaller request will |
| 404 | `not_found` | No such endpoint |
| 405 | `method_not_allowed` | Another method than the endpoint's |
| 408 | `timeout` | The upload took more than 15 s from its headers |
| 413 | `too_large` | Over 1 MB (1,048,576 bytes) |
| 422 | `off_map` | A point outside the maps' coverage (see `/v1/health`) |
| 422 | `not_near` | On the map, but nothing the trip can use within 500 m (snap: within its `maxDistance`) |
| 422 | `no_route` | The points can't be joined |
| 422 | `disconnected_maps` | Consecutive legs snap more than 50 m apart on different maps |
| 422 | `search_exhausted` | A search ran out of work: a route's search reached 8 million settled directions, or a leg's searches 64 million, or a request's shared allowance ran out (matrix, detours, isochrone, sketch, annotate, a loop's legs). A route's message says why for a rider: "That's too far to plan by bike." |
| 422 | `no_transit`, `no_share` | Nothing runs then, or no share bike for that trip |
| 422 | `unknown_ref` | A route's stop given by `ref` names nothing the server knows, or something that has gone ([Stops given by ref](#stops-given-by-ref)) |
| 422 | `no_trip_end` | A route's stop given by `ref` names an area or a postcode, not somewhere a trip ends |
| 429 | `rate_limited` | A plan limit, or a pool an admission extension adds, is full; `Retry-After` is always present |
| 429 | `monthly_limit` | The key's plan has used this month's requests; `Retry-After` is the seconds until 00:00 UTC on the 1st. Don't retry before then |
| 503 | `busy` | The server is full or a lookup couldn't answer in time; `reason` says why: `queue` (twice the worker count is already uploading, parsing or waiting, or no worker came free within 5 s), `lookup` (looking up a stop's `ref` was busy or timed out — a client can retry the route with plain coordinates), or `timeout` (a mounted endpoint's work deadline elapsed) |
| 500 | `internal` | A fault in the server |

A client choosing whether to fall back on another planner: `off_map` is expected outside coverage, `busy` means the server is full (or, with `reason: "lookup"`, that a stop's `ref` couldn't be looked up in time), and `internal` never should be.

The server logs each request: the endpoint, the mode and profile it resolved to (`route bike/safer`, with `custom` for a custom profile), how many points, how it ended, and how long it took. Never where: riders' places stay out of the logs.

## The street choice

Every endpoint that plans on streets (route, snap, loop, sketch, detours, matrix, annotate, isochrone, transit and `profiles/prepare`; a journey per mode) takes the same four fields:

| Field | Means |
|---|---|
| `mode` | How you travel: `bike` (the default; `walk` for transit), `walk` or `car`. Drives are for keys whose plan drives, on `/v1/route`, `/v1/compare`, `/v1/tradeoffs`, `/v1/snap`, `/v1/matrix`, `/v1/isochrone`, `/v1/detours`, and `/v1/profiles/prepare`. |
| `profile` | A built-in's id or `blank`, by mode (below). Absent: `safer` by bike, `chill` on foot, `fastest` by car, `explore` for a loop. |
| `preferences` | Optional. An object of numbers, each from 0.2 to 5 (below). Absent, `null` or `{}`: the profile exactly. |
| `modifiers` | Optional. `newRider`, `cargo`, `stepFree`, `avoidTolls`, `avoidFerries`, each `true` or `false` (below). |

Most also take `sides` (walking sides) and `avoid` (heads-ups), below.

The layers: **mode → profile → modifiers.** A *profile* is a named set of routing preferences for a mode: a *built-in* (we ship it) or a *custom* one, which a rider builds from *blank* or from a built-in as its template. Its *preferences* are the dials it's made of. *Modifiers* are facts about the rider or the trip, sent with every request and never saved in a profile. A custom profile is saved by the client as `{name, mode, start, preferences}`, `start` being `blank` or a built-in's id; to route on it, send `profile: <start>` and its `preferences`. Sending preferences with a built-in is allowed: it's an unsaved custom profile from that template.

```json
{
  "waypoints": [[-90.2555, 38.6075], [-90.2004, 38.6337]],
  "mode": "bike",
  "profile": "blank",
  "preferences": {"residential": 2, "primary": 0.2, "busy": 0.3, "parks": 1.5},
  "modifiers": {"newRider": true}
}
```

**Profiles by mode.** The ids are what riders see, lower-cased.

| Mode | `profile` | Rider sees | What it is |
|---|---|---|---|
| bike | `safer` | Safer | Quiet streets and bike lanes; keeps off busy streets and unsignalized crossings of them, within twice Direct's distance |
| bike | `direct` | Direct | The short way, minding a bike's own sense of streets |
| bike | `explore` | Explore | Parks, paths, vibrant blocks and sights worth a detour |
| bike | `scofflaw` | Scofflaw | Direct, with the liberties a track bike or an alleycat race takes where they save real distance (below). Not for loops or sketches |
| bike | `blank` | the client's words ("Start from scratch") | A reasonable route to build a custom profile from |
| walk | `chill` | Chill | Keeps away from busy streets, through parks and vibrant blocks |
| walk | `direct` | Direct | The quick walk |
| walk | `explore` | Explore | Parks, vibrant blocks and sights |
| walk | `blank` | the client's words | |
| car | `fastest` | Fastest | Fastest drive on empty roads |
| car | `no-highways` | Avoid highways | Keeps off motorways and their ramps (below) |
| car | `fewer-turns` | Fewer turns | Trades a little time for fewer junction turns |
| car | `blank` | the client's words | Neutral road classes, tolls and ferries, with baseline turn and distance prices |

**Blank** is a reasonable route to build from, and every preference does something on it. By bike: the bike profile's own sense of streets (cycleways and quiet streets a little ahead, main roads behind, steps walked), Direct's detour price and 5 s a turn, crossings at half Safer's prices (an unsignalized busy crossing 40 s, at a light 6 s), protected lanes ridden as the cycleways they are, and Safer's detour cap (at most twice Direct's distance and 25 km more). It looks like Direct, a block out of its way for a cycleway or a light. On foot: Direct's walk without its street table (60 s for an unsignalized busy crossing, one side of a busy street at a time, a side without a sidewalk half again). By car (`car-blank`): neutral road classes, tolls and ferries, with a 10 s baseline turn price and modest distance influence so every car preference turns cleanly up and down.

### Preferences

Each preference is a multiplier on what the profile's start already charges for one family, from **0.2 to 5**, 1 being the start exactly. **Up means more of that family in the route, down means less**, for every preference: `secondary: 0.2` keeps off secondary roads, `parks: 2` goes through more parks, `busy: 0.3` keeps off busy streets, `crossings: 2` takes more unsignalized crossings, `turns: 0.5` makes fewer turns, `detour: 2` wanders further. Nothing is ever banned: at 0.2 a road is dear, but still there where it's the only way.

Values are rounded to 32 logarithmic steps (5^(k/16), k from −16 to 16: about 10.6% a step), so a slider end to end asks for 33 values. Rounding isn't an error; the answer echoes the value used, and sending the echo back is the same profile.

**By bike, 23:**

| Preference | What it scales |
|---|---|
| `primary` | primary roads and trunks |
| `secondary` | secondary roads |
| `tertiary` | tertiary roads |
| `residential` | residential and unclassified streets, living streets, `road` |
| `service` | service roads that aren't alleys |
| `alleys` | alleys (`service=alley`); on Scofflaw, its alley price |
| `cycleways` | cycleways, and protected lanes ridden as cycleways |
| `paths` | footways, paths, pedestrian streets, tracks, bridleways |
| `steps` | steps |
| `fastRoads` | any road posted at 64 km/h (40 mph) or more, or with four lanes or more |
| `parks` | stretches in a park |
| `vibrant` | vibrant blocks: active commercial streets (`lively` until 1.2.0, deprecated below) |
| `indie` | independent creative, local-shop, and DIY corridors (`.char` sidecar) |
| `nightlife` | bars, breweries, music venues, and late-night corridors (`.char` sidecar) |
| `food` | restaurant rows, cafes, bakeries, and food markets (`.char` sidecar) |
| `culture` | museums, galleries, theatres, libraries, and heritage streets (`.char` sidecar) |
| `waterfront` | promenades and streets facing water (`.char` sidecar) |
| `sights` | passing a sight worth a detour |
| `busy` | riding along a busy street (a moderate one at half strength) |
| `crossings` | crossing a busy street, turning across or joining its traffic, through a busy junction, crossing a moderate one |
| `turns` | a turn of 30° or more |
| `detour` | how far out of the way (and the detour cap's allowance) |
| `hills` | climbs: below 1 keeps off them, above 1 seeks them |

**On foot, 21:** `primary`, `secondary`, `tertiary`, `residential`, `service`, `alleys`, `paths` (cycleways included: a cycleway is a path to a walker), `steps`, `parks`, `vibrant`, `indie`, `nightlife`, `food`, `culture`, `waterfront`, `sights`, `busy` (walking beside a busy street; one on a vibrant block at half strength), `crossings` (unsignalized busy and moderate crossings), `detour`, `sidewalks` (up keeps off a side of the street mapped without one: 0.2 nearly ignores it, 5 makes it cost 3.5 times), `hills`. No `turns`, `fastRoads` or `cycleways`.

Multiple positive street-character channels combine with a capped convex boost (`exp(max_b + 0.35 * (sum_b - max_b))`, capped at `max(3.5, max_single_factor)` and at most `5.0`) so stacking several themes never causes runaway detours, while values below `1.0` apply multiplicative avoidance (`factor^score`). Graphs without a `.char` sidecar fall back cleanly on `vibrant` using `.areas` vibrant flags without double-counting.

**Custom `.char` channels (`character`):** self-hosters building custom channels into a `.char` sidecar (`SWCHAR01`) can weight them via the optional `character` object (`{"channel_name": 0.2..=5.0}`, snapped to the same 32 logarithmic steps) on `POST /v1/route`, `POST /v1/loop`, `POST /v1/tradeoffs`, `POST /v1/compare`, and `POST /v1/profiles/prepare`. Built-in channel names (`vibrant`, `indie`, `nightlife`, `food`, `culture`, `waterfront`) must be sent in `preferences`; sending them in `character` answers `400 bad_request`. `character` is refused on `car` and `scofflaw`, and unknown channel names or graphs without a `.char` sidecar answer `400 bad_request`.

**By car, 11:**

| Preference | What it scales |
|---|---|
| `motorways` | motorways and motorway links |
| `trunks` | trunk roads and trunk links |
| `primary` | primary roads and primary links |
| `secondary` | secondary roads and secondary links |
| `tertiary` | tertiary roads and tertiary links |
| `residential` | residential and unclassified streets, living streets, `road` |
| `service` | service roads |
| `tolls` | OSM toll ways (`toll=yes`) |
| `ferries` | car ferries |
| `turns` | junction turn and bend penalties (on `fewer-turns` and `blank`) |
| `detour` | distance influence (on `blank`) |

**`lively` (deprecated):** `vibrant`'s name until 1.2.0. Starting in 3.5.0, `GET /v1/health` no longer advertises `lively` in `modes.<mode>.preferences`, `takes`, or `renamed` (`renamed` is `{}`), and `profile.preferences` echoes only `vibrant`. Requests may still quietly send `lively` during 3.5.x (it maps to `vibrant`; sending both with differing values answers 400), and walk `areas` still carries `lively` beside `vibrant` for backwards compatibility. A profile's `id` is unchanged under either name. `lively` input parsing and CLI `lively_*` aliases are slated for removal in 4.0.0.

**`hills`:** 0.2 keeps off climbs at the bike's full strength (strength 2), 0.45 is the gentler setting walks use (strength 1), 5 seeks them, 1 is neither. **A built-in with only `hills` set stays a built-in**: it's searched exactly as the built-in with a hill setting, with the built-in's estimates and work limits; any other preference makes a custom profile. A rider-level "avoid hills" setting is the client's to send as a default `hills` with every profile that doesn't set one.

**Which preferences a profile takes:** every one on `blank` and Safer; Direct takes no `crossings` (there's nothing to scale); Scofflaw takes `hills` and `alleys` only. By car, `blank` takes all 11; `fewer-turns` takes every one but `detour`; `fastest` and `no-highways` take every one but `turns` and `detour`. Health's `modes.<mode>.takes` lists them per profile; an editor should hide the others on that template. On Direct, `crossings` at 1 is fine and any other value is refused; the same for unpriced preferences on Scofflaw and car built-ins. Explore has taken `turns` since 1.5.0, when its turns gained a price.

### Modifiers

| Modifier | Means |
|---|---|
| `newRider` | By bike: keeps off secondary roads, on Safer and on every custom profile. Built-in Direct and Explore ignore it. |
| `cargo` | By bike: keeps off main roads, steep streets, rough surfaces, steps and narrow ways, and slows on climbs. Scofflaw ignores it. |
| `stepFree` | On foot: keeps off steps, steep ramps, rough ground and narrow ways. |
| `avoidTolls` | By car: strong soft penalty (20× cost) on OSM toll ways (`toll=yes`). Never bans a toll-only bridge or tunnel, and preserves realistic driving durations. |
| `avoidFerries` | By car: strong soft penalty (20× cost) on car ferries. Never bans a ferry-only island, and preserves realistic driving durations. |

A modifier for another mode is refused when `true` (`stepFree`, `avoidTolls` or `avoidFerries` by bike; `newRider`, `cargo`, `avoidTolls` or `avoidFerries` on foot; `newRider`, `cargo` or `stepFree` by car); `false` is always fine. A journey takes the three bike and walk modifiers (`newRider`, `cargo`, `stepFree`): each applies to its own mode's legs.

### Refusals

400 `bad_request`, a few of the messages:

| Asked | Message |
|---|---|
| `profile` is a mode (`bike`, `walk`, `foot`, `car`) | profile is the kind of route (safer, direct, explore, scofflaw, chill, fastest, or blank) and mode is bike, walk or car. Send mode: "bike". |
| another mode | There's no foot mode. |
| `mode: "car"` from a keyed plan without driving (`driving: false` in `clients.json` or an admission extension that gates driving) | `400 bad_request` ("There's no car mode.") or `403 not_in_plan` with `feature: "driving"`. Keyless local servers allow `mode: "car"` on `/v1/route`, `/v1/snap`, `/v1/matrix`, `/v1/isochrone`, `/v1/detours`, and `/v1/profiles/prepare`. |
| `mode: "car"` on `/v1/loop`, `/v1/sketch`, `/v1/annotate`, or `/v1/transit` | There's no car mode for loop. |
| an unknown profile | There's no profile called calm for bikes. (or "for walks", "for drives") |
| Scofflaw on a loop or sketch | Loops can be safer, direct, explore or blank. (Sketches ...) |
| an unknown preference | There's no preference called park. |
| another mode's preference | sidewalks is a walking preference. / motorways is a driving preference. / turns is a bike and driving preference. |
| a value out of range, or not a number | parks is a number from 0.2 to 5. |
| `preferences` not an object | preferences is an object of numbers, like {"parks": 2}. |
| a preference the template doesn't price | Direct doesn't price crossings, so there's nothing to turn up or down. Start from blank to set crossings. (or "Fastest doesn't price turns, ...") |
| other preferences on Scofflaw | Scofflaw takes only hills and alleys. |
| an unknown modifier | There's no modifier called wheels: newRider, cargo, stepFree, avoidTolls or avoidFerries. |
| a modifier that isn't `true` or `false` | The modifier cargo is true or false. |
| `modifiers` not an object | modifiers is an object, like {"newRider": true}. |
| a field the endpoint doesn't take | There's no field called vibe in a route request. |
| a preference sent at the top | hills is a preference: send it in preferences, like {"preferences": {"hills": 2}}. |
| a modifier sent at the top | cargo is a modifier: send it in modifiers, like {"modifiers": {"cargo": true}}. |
| `stepFree: true` by bike or car | stepFree is a walking modifier. |
| `newRider` or `cargo` `true` on foot or by car | newRider is a bike modifier. / cargo is a bike modifier. |
| `avoidTolls` or `avoidFerries` `true` by bike or on foot | avoidTolls is a driving modifier. / avoidFerries is a driving modifier. |

## Every answer

Every successful answer has, beside its own fields:

- **`meta`**: `engine` (`"sidewinder"`), `version`, `ms` (left out where the answer is served from bytes kept ready: places tiles and tags), `work` (directions settled, every search's, where a search ran), `maps` (the road maps the answer used, each once, in the order first used: `{region, builtAt, osmAsOf}`), and on places answers, routes and loops with `passPlaces`, and route-shaped answers with `landmark` cues, `places` (the places snapshots consulted, always a list of `{region, builtAt}`; empty when none covers the trip), with `placesError` where a landmark's places couldn't be read ([Cues](#cues-which-opening-and-whats-at-the-corner)). Transit and journeys add `transit` and `share`, diagnostic blocks. These are for logs and checks; cache by health's `version` and `maps[].builtAt` (below).
- **`attribution`**: the credits for what the answer carries, each once. Map answers carry OSM's, and endpoints that route with elevation (`route`, `loop`, `sketch`, `transit`, `journey`) Copernicus DEM's too, when the map carries elevation:

```json
"attribution": [
  {"source": "osm", "credit": "© OpenStreetMap contributors", "licence": "ODbL-1.0",
   "url": "https://www.openstreetmap.org/copyright",
   "licenceUrl": "https://opendatacommons.org/licenses/odbl/1-0/"},
  {"source": "copernicus-dem", "credit": "Elevation: Copernicus DEM", "licence": "Copernicus-DEM",
   "url": "https://dataspace.copernicus.eu/explore-data/data-collections/copernicus-contributing-missions/collections-description/COP-DEM",
   "notice": "Elevation data produced using Copernicus WorldDEM-30 © DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved. Elevation data produced using Copernicus WorldDEM™-90 © DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved. The organisations in charge of the Copernicus programme by law or by delegation do not incur any liability for any use of the Copernicus WorldDEM-30. The organisations in charge of the Copernicus programme by law or by delegation do not incur any liability for any use of the Copernicus WorldDEM™-90."}
]
```

  **One shape for every credit, in every answer (1.1.1):** required `source`, `credit` and `licence`; optional `url` (where the credit links), `licenceUrl` (the licence's own text, where the licence names one version: ODbL, CC0, CC BY 4.0, CC BY-SA 4.0, CDLA Permissive 2.0, Apache 2.0), `notice` (words to show word for word) and `updatedAt` (when the data last changed), each left out when absent. A module may add its own field: a timetable's credit carries `feed`, which is how to tell it from the rest. `source` is a stable id: `osm`, `copernicus-dem`; a places source's slug (`osm`, `wikidata`, `foursquare`, `overture`, `wikivoyage`) or, for a provider through Overture, its bit's slug (`meta`, `alltheplaces`); `transit:<feed>`; `share:<system>`. `licence` is unchanged from before: an SPDX id where there is one, else the ledger's word (`agency-terms`, `cc-by`). Each credit is listed once: two items merge only when every field is equal, so a client showing each distinct `credit` once may still get two items with the same words (Irish Rail, Luas and Dublin Bus). Which answers carry which:

  | Answers | `attribution` |
  |---|---|
  | `route`, `compare`, `tradeoffs`, `loop`, `sketch` | OSM, Copernicus DEM (when the map has elevation); a route or loop with `passPlaces`, or a landmark (`cues`), adds the credits of the places it names |
  | `snap`, `annotate`, `detours`, `matrix`, `isochrone` | OSM |
  | `POST /v1/transit` | OSM, Copernicus DEM (when the map has elevation), and the feeds of the options returned |
  | `POST /v1/journey` | OSM, Copernicus DEM (when the map has elevation), the feeds of any transit rides, and the share systems of the returned options |
  | `POST /v1/transit/last-departure`, `GET /v1/transit/board` | The feeds behind the assessment (or the lines shown, on a board) |
  | `health`, `/v1/coverage`, `/v1/transit/sources`, `profiles/prepare` | None: they describe, they don't deliver map data |

  Copernicus's `notice` carries the licence attribution text for GLO-30 and GLO-90: include it wherever you display heights, climbs, or grades. Maps built without elevation omit the `copernicus-dem` entry.
- **`profile`**, on every answer to a request with a street choice: what it was routed on.

```json
"profile": {
  "start": "blank",
  "id": "p2-3e7b5aff06d9f735",
  "estimate": "preparing",
  "preferences": {
    "primary": 0.2, "secondary": 1.0, "tertiary": 1.0, "residential": 2.022,
    "service": 1.0, "alleys": 1.0, "cycleways": 1.0, "paths": 1.0, "steps": 1.0,
    "fastRoads": 1.0, "parks": 1.495, "vibrant": 1.0, "indie": 1.0, "nightlife": 1.0,
    "food": 1.0, "culture": 1.0, "waterfront": 1.0, "sights": 1.0, "busy": 0.299,
    "crossings": 1.0, "turns": 1.0, "detour": 1.0, "hills": 1.0
  }
}
```

| Field | Means |
|---|---|
| `start` | The profile asked for: a built-in's id or `blank`. |
| `preferences` | Every canonical preference of the mode, as used, rounded to three decimals (an object, in no set order). |
| `character` | Optional. Present when custom `.char` channels were sent in `character`, echoing each channel's stepped multiplier rounded to three decimals. |
| `id` | `p2-` and 16 hex digits: FNV-1a over the mode (`bike`, `walk`, or `car`), the start and each preference's step. The same profile always has the same id; a built-in with none has one too. |
| `estimate` | How a long leg (25 km or more) was bounded on the answer's maps, the worst of them: `own`, `shared`, `preparing` or `none` ("Long trips and `estimate`", below). It never changes the route, only how fast a long one is found. |

A journey's is **`profiles`**: `{"walk": {...}, "bike": {...}}`.

**Caching.** Key an answer by the request (every field, `avoid`'s entries including `polygon` and `hard`, and any waypoint `heading` and `headingTolerance` included), `meta.version` (or health's `version`), the `builtAt` of every region whose coverage holds any of the trip's points (health's `maps[].builtAt`), and for a custom profile its `profile.id`. The answer is the same for the same request on the same builds.

### Driving

`POST /v1/route`, `POST /v1/snap`, `POST /v1/matrix`, `POST /v1/isochrone`, `POST /v1/detours`, and `POST /v1/profiles/prepare` take `mode: "car"` on a keyless local server and for any key whose plan permits driving (`driving: true` in `clients.json`, the internal plan, or an admission extension granting the `driving` capability). A drive is counted and limited like any other request on those endpoints, shares its plan's search capacity and the server's `admission.car` concurrency pool, and caps search work at 16,000,000 settled directions per request (`car::REQUEST_WORK`). Times are for empty roads, with the model's waits at lights and junctions: there's no live traffic.

Where a keyed plan doesn't permit driving: an admission plan without `driving` answers 403 `not_in_plan` with `feature: "driving"`; a store or environment key without driving gets 400 `bad_request`, "There's no car mode." Every other street endpoint (`/v1/loop`, `/v1/sketch`, `/v1/annotate`, `/v1/transit`) refuses `mode: "car"` with `"There's no car mode for loop."` (and the equivalent for other endpoints).

**How far:** a drive's legs on `/v1/route` have no length limit where the graph's long-trip hierarchy carries the car (`/v1/detours` still caps its ends at 90 miles / ~145 km); on a graph built without a car hierarchy, a driving leg is at most 100 km in a straight line (400 `too_far`).

**Where drives route:** `/v1/health` lists `modes.car` while driving is offered (below, "Health"), and `/v1/coverage` includes `"car"` in `routing.profiles` whenever the caller's grant permits driving (including unauthenticated callers on a keyed server when a configured plan offers driving, matching `/v1/health`) and the loaded graph carries car ways. Internal health (a key on an internal plan) also adds `driving: true` to each `maps[]` entry whose map has car facts. A map without them answers drives with 422 `off_map`, "There's no driving map there yet."

**Profiles:** `fastest` (the default), `no-highways`, `fewer-turns`, and `blank`:

- `no-highways` keeps off motorways and their ramps, like a map app's "avoid highways": a drive uses one only where there's no way round, or the way round takes at least three times as long as the motorway (a river crossing on a motorway bridge, say). Trunk roads are not avoided.
- `fewer-turns` trades a little time for fewer left, right, sharp and U-turns at junctions: about a third fewer for 2-4% more time on the median drive, and at most about 19% more on our test drives (nothing caps it: a drive that saves several turns can pay more).
- `blank` (`car-blank`) starts from neutral road classes, tolls, and ferries with a 10 s baseline turn price and modest distance influence, so all 11 car preferences can be scaled up or down.

**Preferences and modifiers:** drives accept 11 `preferences` (`motorways`, `trunks`, `primary`, `secondary`, `tertiary`, `residential`, `service`, `tolls`, `ferries`, `turns`, `detour`, with `turns` unpriced on `fastest`/`no-highways` and `detour` unpriced on `fastest`/`no-highways`/`fewer-turns`) and two `modifiers` (`avoidTolls` and `avoidFerries`, each applying a 20× soft cost penalty on OSM toll ways or car ferries without banning toll-only bridges or ferry-only islands). All car profiles and modifiers report the drive's real empty-road time, waits included; preference and modifier penalties never inflate reported `duration` or step durations. `sides` is refused on a drive (400 "Sides is a walking setting." when `true`). Heads-ups work as for bikes: one with `mode: "car"` matches only drives, a bike or walk heads-up does not affect a car, and one without `mode` applies to any.

A drive has the bike answer's shape. `infra` and `crossings` are empty. Steps add `ref`, `destination` and `exit` where mapped, omitting empty fields; ferry steps omit them. Integer step durations sum to the route's integer `duration`, including trips with stops. Time means empty-road travel plus the model's waits, not live traffic.

A leg over 100 km in a straight line on `/v1/route` or `/v1/detours` returns 400 `too_far` before snapping, unless its graph's long-trip hierarchy carries the car: there a drive's legs have no length limit on `/v1/route` and run out only on the search limits, with 422 `search_exhausted` (`/v1/detours` still caps its ends at 90 miles / ~145 km). A route point without a usable car street within 500 m returns 422 `not_near`. Snap keeps its required `maxDistance` (greater than zero, at most 50 m) and optional `kind`; it returns `not_near` when no car street meets that tighter bound. Car support on `/v1/matrix`, `/v1/isochrone`, `/v1/detours`, and `/v1/profiles/prepare` is detailed under each endpoint below. Other validation, search limits and errors follow the bike contract.

### Walking sides

By default, a walk keeps to one side of a moderate or busy street and
pays for a crossing where it crosses. The six route-search endpoints accept an
optional `"sides"`: leave it out for the default (on for walks), send
`false` to walk the street's centreline as before 0.22.0, or `true` to ask
for sides explicitly. `true` with a bike profile answers 400 `bad_request`;
`false` with a bike is harmless. A client that sends the field must include
it in its cache key.

The original points choose the side; within 2 m of the road's centreline
either side is allowed. A walk changes sides between junctions only at a
mapped crossing, so a point across a busy road with no crossing may take a
longer way round, or answer `no_route` on a map with no way across. Crossings
and corners are priced the same way through routes, loops, sketches, matrices,
isochrones and detours. Returned geometry still follows OSM centrelines. A side whose
sidewalk is mapped as absent costs half again (the map's `way_sides`
section); unknown sides are neutral.


### Private streets

On a map rebuilt with private streets' facts (each region from its next
rebuild; its `builtAt` changes, the version doesn't), a trip that starts
or ends inside a gated community or private-street estate ends there, on
its street, by bike and on foot, for every profile. Streets closed to riders
only by `access=private` (or `bicycle=private`, `foot=private`) are used at
a trip's ends only: in the area of private streets its start or its
destination is in, and a waypoint is an end of both its legs. A gate that's
closed only because it's private lets those trips through; a private gate
across a through street stays closed. A bike may walk a private one-way
the wrong way where walkers may go, as on a public one. Nothing else changes: a trip with neither end inside routes as before (on a leg
over 25 km without its own hierarchy weights, an approximate search can pick
another route of about the same cost), and `bicycle=no` or `foot=no` still
closes a street. `/v1/route`, `/v1/snap` and (since 1.1.2) `/v1/matrix`
place points this way, and their heads-ups (`avoid`) count private streets
inside a gate; `/v1/detours`, `/v1/isochrone`, `/v1/loop`, `/v1/sketch` and
`/v1/annotate` keep to public streets. Scofflaw may go through any estate
or private gate (`liberties` kind `private`, below); in the estates its own
trip starts or ends in it rides as any profile does, with no liberty. Steps
name a private street as any other; its sidewalks are unknown to `sides`.


### Heads-ups: `avoid`

The six route-search endpoints accept optional `avoid`, a list of up to 64
point or polygon entries:

```json
{"avoid": [
  {"id": "spot:123", "point": [-90.25, 38.61], "radius": 15, "penalty": 120, "mode": "bike"},
  {"id": "zone:bridge", "polygon": [[-90.251, 38.609], [-90.249, 38.609], [-90.249, 38.611], [-90.251, 38.611], [-90.251, 38.609]], "hard": true}
]}
```

Each entry has only these fields:

| Field | Means |
|---|---|
| `id` | Required string, 1–64 characters. Returned unchanged. |
| `point` | Point entry: pair `[lng, lat]`, on Earth. Exactly two finite numbers. Supply either `point` or `polygon`, not both. |
| `radius` | Point entries only. Finite metres, 1–50 inclusive; default 15. |
| `polygon` | Polygon entry: 3 to 64 finite `[lng, lat]` vertices (open or GeoJSON closed ring, non-self-intersecting, no consecutive duplicates). Bounding box width and height must each be at most 25 km, area must be between 1 m² and 100 km², aggregate polygon area across a request is at most 100 km², and total matched avoid edges are at most 50,000. Supply either `point` or `polygon`, not both. |
| `penalty` | Finite cost, 0–3600 inclusive; default 120. Seconds on an ideal street, like turn costs. Ignored when `hard: true`. |
| `hard` | Optional boolean, default `false`. When `true`, matched stretches are strictly excluded instead of penalized (usable on both points and polygons, across bike, walk, and car). |
| `mode` | Optional `bike`, `walk` or `car`; omitted applies to all modes. Other-mode entries are ignored. |

Invalid entries, extra entry fields, more than 64 entries, wrong types or
`null` answer 400 `bad_request`, with `{"code":"bad_request", "message":
"Couldn't read that request: ..."}`. Other ordinary request fields
retain their existing handling. An empty `avoid` list is valid.

On each searched map, a point entry matches **every usable stretch** whose
geometry passes within its radius, and a polygon entry matches **every usable
stretch** whose geometry intersects the polygon (endpoint inside, crossing the
boundary, or touching the boundary), in either direction. Parallel streets,
the far carriageway and bridges at the same location can all match.
Penalties from different soft entries add. Each traversal pays the stretch's
addition once; a partial first or last stretch pays its travelled share.
Soft entries (`hard: false`) are preferences: endpoints snap as before, and a
route can still take the affected street when going round costs more. Hard
exclusions (`hard: true`) forbid traversing and snapping onto matched stretches
(returning 422 `no_route` if all paths are blocked, or 422 `not_near` if no
unblocked street remains within snap range), and bypass Turn-Table CCH shortcuts
so exclusions are enforced identically across bike, walk, and car on routes,
matrices, isochrones, detours, loops, and sketches. Additions never change
reported moving time, distance, climbing or instructions for the same travelled
path. The client filters visibility, moderation and expiry before sending;
Sidewinder keeps no reports and reads no note text.

Requests that supply `avoid` get an additive object, including empty lists:

```json
"avoid": {"matched": ["spot:123"], "used": []}
```

`matched` lists entries that resolved on at least one searched map. `used`
lists entries whose matched stretches the final route travels for a positive
distance, even if their penalty was zero. Both follow request order; an entry
appears once across all legs/maps. Repeated ids remain repeated entries.
For `/v1/loop`, `used` means the chosen closed route, excluding discarded
candidates. For `/v1/sketch`, it means the returned fit. For `/v1/detours`, it
means the base trip without stops, not hypothetical trips through stops.
`/v1/matrix` and `/v1/isochrone` return only `matched`: there is no single
returned route to call `used`. Without `avoid`, the response has no `avoid` object.

**Clients caching routes must include `avoid` in the cache key**, including
its entries, mode, radius, polygon, hard flag and penalty (or their equivalent defaults),
plus any waypoint `heading` and `headingTolerance`, as well as the existing model, version and map builds. This addition needs no
version bump or map rebuild; requests without `avoid` keep their answers.


## POST /v1/snap

Resolves a manually placed waypoint onto a nearby street or path before the
client adds it to a route. The client chooses a visible map target and a
small radius; Sidewinder checks that target against the routable map.

```json
{
  "point": [-90.2432, 38.6036],
  "mode": "bike", "profile": "safer",
  "maxDistance": 15,
  "kind": "street"
}
```

| Field | Means |
|---|---|
| `point` | Exactly two finite numbers, `[lng, lat]`, on Earth. |
| `maxDistance` | Required finite radius in metres, greater than 0 and at most 50. |
| `mode`, `profile`, `preferences`, `modifiers` | The same defaults, settings and validation as `/v1/route`. |
| `kind` | Optional `street` or `path`. Omitted means either. `path` includes cycleways, footways, paths, pedestrian ways, steps, bridleways, platforms and corridors. `street` includes the other road classes and living streets. Tracks accept either kind: a base map can draw them as roads, while a designated-bike overlay draws them as trails. |
| `heading` | Optional compass heading in degrees `[0, 360)`, clockwise from true north. Restricts snapping to usable directed edges whose travel bearing at the projected segment lies within `headingTolerance` of `heading`. |
| `headingTolerance` | Optional tolerance in degrees `(0, 180]`, default `45`. Requires `heading`. |

The answer is `{"point": [lng, lat], "distance": metres}`, with `attribution`, `meta` and `profile` (plus `bearing`, the matched edge's travel bearing in degrees `[0, 360)`, when `heading` is supplied). `point` lies on
the selected graph geometry and `distance` is its distance from the requested
point, no greater than `maxDistance`. This keeps the ordinary snapping rules:
profile access, small disconnected islands, closed gates, motorway/trunk,
tunnel and ferry exclusions. Scofflaw still uses ordinary bike endpoint
access, as `/v1/route` does; it does not enable placing a point on an otherwise
forbidden endpoint.

The projection is checked again with ordinary `/v1/route` snapping on the
same map and with the same settings (and the same `heading` / `headingTolerance`
when supplied). If that would move it, or switch the
requested kind, the request answers 422 `not_near`. A kind filter therefore
cannot put a waypoint behind a closed gate that routing would snap away from.
No matching way within the radius (or within `headingTolerance` when `heading`
is set) also answers `not_near`; no map answers 422 `off_map`. Invalid
coordinates, radius, kind, heading, headingTolerance or settings answer
400 `bad_request`.

This establishes an endpoint, not a route to another endpoint. Clients must
still plan adjoining legs before accepting a waypoint: disconnected
networks, direction rules and a different region chosen for a full trip can
prevent a route. This endpoint takes no `sides` or `avoid`: they are refused,
as any field it doesn't take.


## POST /v1/route

**The request:** the street choice, and:

```json
{
  "waypoints": [[-90.3245, 38.6128], [-90.2555, 38.6075]],
  "mode": "bike", "profile": "safer"
}
```

| Field | Means |
|---|---|
| `waypoints` | 2 to 30 points, `[lng, lat]`; anything after the first two numbers is ignored. There's no limit on how far apart they are: a leg too long to search answers 422 `search_exhausted`. A waypoint can also be an object, a stop or a pass-by point ([Pass-by points](#pass-by-points)), or a stop given by an id, `{"ref": id}` ([Stops given by ref](#stops-given-by-ref)). |
| `mode`, `profile`, `preferences`, `modifiers` | The street choice ([above](#the-street-choice)). Walks have Sidewinder's map areas built in. |
| `sides`, `avoid` | Walking sides and heads-ups (above). |
| `parkNames` | Optional boolean, default `false`. Adds `parks` spans for bikes and walks. Absent or false leaves the answer unchanged. |
| `rampCrossings` | Optional boolean, default `false`. On maps whose health has `carRoads: true`, add motorway and ramp crossings to `crossings` (below). No additions on older maps. Requires `crossings: true`. |
| `geometry` | Optional: `"geojson"` (default), `"polyline"` (Google Encoded Polyline at 5 decimals, `(lat, lon)` order), or `"polyline6"` (same at 6 decimals, quantized directly from the kept simplified coordinates). Polyline responses omit per-point elevation; `ascent` and `descent` are still returned. |
| `steps` | Optional boolean, default `true`. `false` skips turn-by-turn instruction generation, stops pinning step anchors in simplification, and omits `steps` from the answer. Refused (`400 bad_request`, `"cues requires steps: true."`) when `cues` is non-empty. |
| `classes` | Optional boolean, default `true`. `false` skips building `classes`, stops pinning class-change anchors in simplification, and omits `classes` from the answer. When `steps` is `true`, each step's `roadClass` and `traffic` are still populated. |
| `infra` | Optional boolean, default `true`. `false` skips bike infrastructure extraction, stops pinning infrastructure anchors, and omits `infra` from the answer. |
| `crossings` | Optional boolean, default `true`. `false` skips all crossing detection, stops pinning crossing anchors, and omits `crossings` from the answer. Refused (`400 bad_request`, `"rampCrossings requires crossings: true."`) when `rampCrossings` is `true`. |
| `summary` | Optional boolean, default `true`. Includes a standardized `summary` of measured route facts (distance, duration, climbing, turns, traffic stress, bike infrastructure, crossings, surfaces, parks, and street `character` with up to 5 named highlights when `.char` or `.areas` is loaded). Send `summary: false` to omit it. Slim callers wanting to skip turn-instruction and crossing scans completely should send `steps: false, classes: false, infra: false, crossings: false, summary: false`. |
| `explain` | Optional boolean, default `false`. When `true`, includes an `explanation` object breaking down how the active cost model priced the route's stretches and turns. |
| `character` | Optional object mapping custom `.char` channel names to multipliers in `0.2..=5.0` (bike and walk only; refused on `car`, `scofflaw`, built-in channel names, unknown custom channels, or graphs without `.char`). |
| `characterPlaces` | Optional boolean, default `false`. When `true` on bike/walk routes with `summary: true`, queries the mounted `PlaceSource` along each `summary.character.highlights[]` span (`corridor: 35 m`, `limit: 3`, theme-filtered and excluding `"chain"` unless only `"vibrant"`, honoring `passPlaces.openAt`/`openFilter` when sent, otherwise `at`) and populates `highlights[].places` (omitted gracefully when no place source is mounted or when busy). |
| `at` | Optional local wall-clock departure time (`YYYY-MM-DDTHH:MM` or `YYYY-MM-DDTHH:MM:SS`, no UTC `Z` or timezone offset; bike and walk only). When the loaded `.char` sidecar carries `tod_periods`, modulates urban street-character channels (`vibrant`, `indie`, `nightlife`, `food`, `culture`, and custom channels) by `0.35 + 0.65 * activity` interpolated cyclically across local morning/day/evening/late periods (quantized to 15-minute buckets; `waterfront` is never attenuated). Also used for `characterPlaces` opening-hours filtering when `passPlaces.openAt` is absent. |
| `alternatives` | Optional boolean or object ([Alternative routes](#alternative-routes)). Omitted or `false` returns no alternatives and leaves the answer unchanged. `true` or an object (`{count, maxExtraDuration, maxStretch, maxOverlap}`) asks for up to 3 genuinely distinct alternative routes across bike, walk, and car (2-stop routes only; cannot be combined with `passPlaces` or pass-by waypoints). Explicit `null` or unknown keys answer 400 `bad_request`. |
| `passPlaces` | Optional object (1.1.0): go a little out of the way to pass places worth seeing ([below](#passing-places-worth-seeing)). |
| `cues` | Optional list (1.6.0): what a turn step says beside its direction, `"ordinal"` ("the 2nd left") and `"landmark"` ("at the FamilyMart"), where the engine is sure ([Cues](#cues-which-opening-and-whats-at-the-corner)). Absent or empty leaves the answer unchanged. Requires `steps: true`. |
| `optimize` | Optional objective when paired with `budget`: `comfort`, `scenic`, `vibrant`, `indie`, `nightlife`, `food`, `culture`, `green`, `waterfront`, `quiet`, or `flat` for `bike` and `walk`; `no-highways`, `fewer-turns`, or `flat` for `car`. Refused (`400 bad_request`) without `budget`, for another mode, or when combined with custom `preferences`/`character`. Defaults to `comfort` (bike/walk) or `no-highways` (car) when `budget` is sent without `optimize` or custom `preferences`/`character`. |
| `budget` | Optional duration-budget object `{relativeTo, extraDuration, maxDuration, compareBaseline}`: sweeps an approximate Pareto ladder for `optimize`—or for caller-supplied `preferences` and/or `character` when `optimize` is omitted (`budget.optimize` reports `"custom"`)—and returns the single highest-objective non-dominated route whose measured duration stays within budget (at least one of `extraDuration` in `0..=7200` s or `maxDuration` in `1..=86400` s is required; `relativeTo` defaults to `direct` for bike/walk and `fastest` for car; `compareBaseline` defaults to `true`). Cannot be combined with `profile` (send `budget.relativeTo` instead), `passPlaces`, or both `optimize` and custom `preferences`/`character`. Returns `422 no_route` if no route fits within an absolute `maxDuration`. |

**Islands of the map.** Some pieces of the map join nothing else in OpenStreetMap's data: an airport terminal's walkways, a quarry's or a campus's roads behind a gap in the mapping. A point there snaps to the piece, as any point snaps to its nearest street, and a trip within the piece is planned within it. When a leg can't be joined and one of its ends is on such a piece (under 5,000 stretches, without the leg's other end), that end is moved to the nearest street off it within 500 m of the point asked for, and the leg is searched again. The route's line then starts (or ends) at the moved point, so a client can show the gap between the point asked for and the line's first (or last) coordinate. A stop the leg before already ended at isn't moved; nor is an end with no other street within 500 m, which answers `no_route` as before. Drives are unchanged. `/v1/snap` doesn't move points: it has no other end to judge by. `/v1/matrix`, `/v1/detours`, loops and isochrones don't either.

**Alleys.** The `alleys` preference counts public alleys (`service=alley`, not private) as more or less than the profile's own: Safer at 3.3 (about a quiet residential street, a little better) rides alleys for 7-8% of the way on typical grid cities (under 1% without), Explore at 2.2 uses them for 19-24%, and Scofflaw at 2 for 14-19%. Distance barely changes; Explore and Scofflaw make more turns.

### Pass-by points

A waypoint is `[lng, lat]`, a stop, or an object:

```json
{"waypoints": [[-90.2283, 38.5935],
               {"point": [-90.23554, 38.59841], "pass": true, "maxExtraDuration": 300, "id": "mural-17"},
               [-90.2555, 38.6075]],
 "mode": "bike", "profile": "safer"}
```

| Field | Means |
|---|---|
| `point` | Required: `[lng, lat]`, as a stop's. |
| `pass` | Optional, default `false`. `true` makes the waypoint a pass-by point; `false` or no field is a stop, the same as `[lng, lat]`. |
| `within` | Pass-by points only. Metres, 10 to 200, default 40 by bike and on foot: how near the route's line must come to the point. |
| `maxExtraDuration` | Pass-by points only. Seconds, 0 to 3,600: drop the point if passing it adds more than this to the route's time. Without it, a point the route can pass is always passed. |
| `id` | Pass-by points only. A string of at most 64 characters, the client's own name for the point, echoed in its `passes` entry. |
| `place` | Pass-by points only (1.1.0). A place id from the server's active place source (or an alias resolved by a custom `PlaceSource`), 1 to 128 characters, echoed in its `passes` entry. Where the place source for the region holding the point has that place's outline (a park, a campus), the point is passed within `within` of the outline's edge, or inside it, as `passPlaces` passes it; otherwise at `point`, as without it. An unknown or closed place, or a place source that can't be read, is passed at `point`: never an error. This is how a client keeps the places `passPlaces` picked as the rider goes (below). |
| `heading` | Stops only (`pass` omitted or `false`). Optional compass heading in degrees `[0, 360)`, clockwise from true north. Restricts snapping and start/arrival edge directions to those aligned within `headingTolerance` of `heading`, avoiding wrong-way carriageway snaps and spurious U-turns on divided streets. |
| `headingTolerance` | Stops only. Optional tolerance in degrees `(0, 180]`, default `45`. Requires `heading`. |

A pass-by point is **passed, not reached**: the route counts as passing it once its line comes within `within` metres, from whichever street is cheapest under the route's profile, and it goes on without stopping. Its heading and turn history carry across the point (it is one leg with the stops either side), and it gets no step: no "Waypoint" step and no U-turn. Pass-by points between two stops are passed in the order given, each after the one before. The route never rides back along its way to pass one: it never turns back on a street, and a way out and back round a block is searched again with the way back closed. Stops behave as they always have.

**Dropped, not failed.** A point is dropped, and the leg planned as if it weren't there, when:

- no street the route can ride comes within `within` (none at all, a tunnel or ferry only, or only down a dead end it couldn't ride out of without turning back): `unreachable`;
- no route passes it after the points before it, without riding back along its way: `unreachable`;
- passing it adds more than `maxExtraDuration` seconds: `too_costly`;
- the searches past the leg's points run out of their work: every point left on the leg, `too_costly`, without `extraDuration`.

The leg without its points is searched first, exactly as a request without them would be, with all of its work allowance: a request with pass-by points answers wherever the same request without them does, and fails only where it fails (`no_route`, `search_exhausted`). The searches past the points then share an allowance of their own, 5 million settled directions for the leg less what its search without them took, and never less than 1 million: about 2 s at most on Missouri. Points in a costly order (back and forth between a leg's ends, or shuffled along it) can use it up, and are dropped. `maxExtraDuration` is measured for each point alone, the leg's time past that point against the leg's time without any, a search per point from the same allowance.

A point the route can only pass by riding a street both ways (down a street and back up it, round a block or a turning loop at its end) is dropped as `unreachable`, even where another, costlier way past it exists that the route didn't find in its second search.

- The first and last waypoints must be stops.
- At most 10 pass-by points in a request, within its 30 waypoints.
- An object's unknown field, or a field of the wrong type, is refused (400). `within`, `maxExtraDuration` and `id` on a stop are refused too, and so is `place` ("place is for pass-by points: send it with pass: true."), or a `place` empty or over 128 characters ("A pass-by point's place is a places id of at most 128 characters.").
- Not for drives (`mode: "car"`): 400.

The answer, when the request has any pass-by point, gains `passes`, one entry per pass-by point in request order:

```json
"passes": [
  {"waypoint": 1, "id": "mural-17", "passed": true, "at": 1117, "off": 21, "index": 3, "extraDuration": 30},
  {"waypoint": 2, "passed": false, "reason": "too_costly", "extraDuration": 420}
]
```

| Field | Means |
|---|---|
| `waypoint` | The point's index in the request's `waypoints`. |
| `id` | The waypoint's `id`, when it had one. |
| `place` | The waypoint's `place`, when it had one; `off` is then to the outline's edge (0 inside it), where the index has the outline. |
| `passed` | Whether the route passes it. A dropped point is never passed, even if the line happens to come near it. |
| `at` | Passed points: metres along the route to its closest approach, over the stretches near the point where it's passed. |
| `off` | Passed points: metres from the point to the route's line there, at most `within`. |
| `index` | Passed points: the index into the returned line (`geometry.coordinates` or the decoded polyline) nearest that approach, along the line. |
| `reason` | Dropped points: `unreachable` or `too_costly` (above). |
| `extraDuration` | Seconds passing the point alone adds to its leg, rounded, never below 0. Only when `maxExtraDuration` was sent and the point could be measured. |

Every other field (`steps`, `classes`, `infra`, `crossings`, `meta`'s `work`, which counts every search the leg made, the one without its points included) describes the one route as usual. A leg past points searches more than one without them: about twice as much for one point, a few times for three, tens of times for ten in a city; never more than 5 million settled directions in all, or the leg's own and 1 million where that's more. The search is the leg's own search over (direction, points passed so far), with the leg's estimate at every stage, so long legs keep their hierarchy estimate.

Long legs: routes have no hard distance cap. Search work is limited
to 8 million settled states per search, not per request: a Safer leg can make
several searches. If its first search runs out it fails with 422 `search_exhausted`;
an exhausted Direct reference or retry can instead leave the previous Safer
route in place, without proving that it meets the detour cap.

**The answer:** the line, its turn-by-turn steps, what kind of street each stretch is, its bike infrastructure and the busy streets it crosses, beside `meta`, `attribution` and `profile`:

```json
{
  "distance": 6982, "duration": 1519, "ascent": 86, "descent": 78,
  "geometry": {"type": "LineString", "coordinates": [[-90.32451, 38.61275, 151], [-90.32411, 38.61269, 151], ...]},
  "steps": [
    {"distance": 76.7, "duration": 46, "street": "", "roadClass": "footway", "traffic": "quiet",
     "maneuver": "continue", "text": "Continue", "from": 0, "to": 6},
    {"distance": 44.8, "duration": 9, "street": "Martini Drive", "roadClass": "service", "traffic": "quiet",
     "maneuver": "right", "text": "Turn right onto Martini Drive", "from": 6, "to": 10},
    ...
  ],
  "classes": [[0, 6, "footway", "quiet"], [6, 7, "residential", "quiet"], [7, 16, "service", "quiet"], ...],
  "infra": [[63, 105, "path", ""], [110, 124, "sharrow", "Southwest Avenue"], ...],
  "crossings": [{"index": 7, "coord": [-90.32367, 38.61252], "street": "Manchester Road", "light": false, "kind": "cross", "class": "secondary", "lanes": 2, "maxspeed": 48.3}, ...],
  "meta": {"engine": "sidewinder", "version": "3.3.0", "ms": 18.1, "work": 65588, "maps": [{"region": "north-america", "builtAt": "...", "osmAsOf": "2026-10-12T20:21:35Z"}]}
}
```

| Field | Means |
|---|---|
| `distance`, `duration`, `ascent`, `descent` | The whole trip, rounded: metres, seconds, metres. |
| `geometry` | By default (`geometry: "geojson"`), a GeoJSON LineString whose `coordinates` are `[lng, lat, elevation]`: five decimals (about a metre), elevation in whole metres. Where the elevation tiles have a hole, a point takes its height from the nearest points on the line that have one; it is 0 only on a map built without elevation, or a line with none anywhere. With `geometry: "polyline"` or `"polyline6"`, a Google Encoded Polyline string (`(lat, lon)` order at `1e5` or `1e6` precision, no elevation). The line is simplified with Ramer–Douglas–Peucker (1 m tolerance), and every index in the answer counts points on it (in `geometry.coordinates` or the decoded polyline). |
| `steps` | Omitted when `steps: false`. The turn-by-turn instructions. `distance` is metres to one decimal and `duration` is seconds. `street` is the street's name and `text` the English instruction. `from` and `to` are indexes into the returned line. `roadClass` and `traffic` (quiet, moderate or busy) are whatever covers most of the step. `maneuver` names the turn ([Maneuvers](#maneuvers), below). An unnamed sidewalk or sidepath takes the name of the street it runs beside, and a crosswalk gets `crosses`: the street it crosses. Sidewinder works these out when it builds the map, so no street tiles are needed per request. |
| `classes` | Omitted when `classes: false`. `[from, to, roadClass, traffic]`, plus a fifth item where the surface is rough (cobblestone, gravel, dirt, grass and the like). They run on from each other, from the first point to the last. |
| `infra` | Omitted when `infra: false`. `[from, to, kind, name]` where the route is on bike infrastructure. `kind` is `path`, `protected`, `paint` or `sharrow`, by Sidewinder's rules for bike infrastructure ([TAGS.md](TAGS.md)). `protected` is a cycle track, or a lane behind something physical (`cycleway:*:separation`). |
| `crossings` | Omitted when `crossings: false`. `{index, coord, street, light, kind, class, lanes, maxspeed}`: where the route crosses a busy street, and whether a traffic light is there. `class`, `lanes` and `maxspeed` say what the crossed street is, so a client can choose which unsignalized crossings to warn about (e.g. primary or above, 4 or more lanes, or 56 km/h or more): `class` is the way's OSM `highway` value, with `_link` where it is one (`"primary"`, `"secondary_link"`); `lanes` is the lanes tagged, counted across both directions (a two-way street's `lanes` as tagged, a one-way street's doubled so each carriageway of a divided 2-lane street reads 4; `null` when untagged). `maxspeed` is the posted speed in km/h, the higher of the two directions, `null` when not posted. Where several streets meet at one crossing, the busiest way gives all three (highest class, then lanes, then speed), so a divided street's two carriageways aren't added up. For a turn across traffic (`left`, `right`), they describe the street turned onto or off, the one named in `street`. `kind` is `cross` for a geometric crossing on the returned simplified line (angle, clearance, change of side, nearby hits grouped, bridges excluded, signals within 25 m); `left` or `right` for a turn onto or off one, across its traffic, signalized when a signal is within 25 m of its junction. In countries that drive on the left, a turn across traffic is a right turn, so it's `right` there and `left` everywhere else. On an unsignalized crossing or turn, `stop` says the busy street's traffic stops too: `"all"` at an all-way stop (`stop=all`) within 25 m, `"approach"` where a stop sign on the busy street, 3 to 25 m away, stops it one way only, so traffic the other way may not. `"all"` wins when both are there; there's no `stop` on a signalized crossing or where nothing stops the busy traffic. |
| `meta` | As every answer's ([Every answer](#every-answer)): `work` counts every search a leg made (a Safer leg past its detour cap is searched more than once), and `maps` the maps the trip used, each once in order: a trip that changes map at a stop lists both. `detourCapSkipped: true` when a leg's detour cap couldn't be held because its searches ran out of work (Direct's reference, or a retry with distance weighed more): that leg is the profile's own route, or its last retry, and may run past the cap. Left out otherwise, which is nearly always: it takes a leg tens of kilometres long with a long way round. |
| `parks` | Only with `parkNames: true`: `[from, to, name]` spans strictly inside named OSM `leisure=park` polygons, including small parks. Indexes refer to the returned line (`geometry.coordinates` or the decoded polyline), as with `infra`; endpoints are the park boundary or route endpoint. Holes and travel along a boundary are excluded. Names come only from a nonblank `name`; gardens, cemeteries and other walking-area categories do not supply park names. Overlapping parks can have overlapping spans; entries sort by start, end, then name. Spans may split at waypoints. `[]` when no named park is crossed or that leg’s map has no park-name data. |
| `areas` | Walks only, when map areas are loaded: `{busy, park, vibrant}` (and `lively`, vibrant's old name, deprecated, the same number), metres of the walked stretches in each area, to one decimal. Areas can overlap. These use the map's stretch flags and actual walked length, including partial starts and ends, before the line is simplified. Omitted when the graph has no areas. |
| `passes` | Only when the request has a pass-by point: what became of each ([Pass-by points](#pass-by-points)). |
| `passPlaces` | Only when the request has `passPlaces`: the places the route passes, and what it cost ([Passing places worth seeing](#passing-places-worth-seeing)). |
| `liberties` | Scofflaw only: `{kind, from, to, distance, street}` for each stretch the route takes that a normal bike route wouldn't. `kind` is `wrong_way`, `footway`, `alley`, `private`, `pedestrian` or `stairs`; `from` and `to` are indexes into the returned line (`geometry.coordinates` or the decoded polyline); `distance` is metres; `street` is the way's name, or the street an unnamed sidewalk runs beside, or `""`. Next stretches of the same kind and street are one entry. An empty list when there are none. |
| `summary` | Omitted when `summary: false`. Standardized measured route facts computed as a pure post-pass: `distance` (m), `duration` (s), `ascent` (m), `descent` (m), `turns` (significant turn count matching `steps`), `traffic` (`quiet`, `moderate`, `busy`, each `{meters, share}` summing to `distance`), `infra` (`protected`, `path`, `painted`, `unprotectedBusy`, `other`, each `{meters, share}` summing to `distance`), `crossings` (`{total, signalized, unsignalized, busySignalized, busyUnsignalized, moderateSignalized, moderateUnsignalized}`), `surfaces` (`paved`, `unpaved`, `unmapped`, each `{meters, share}` summing to `distance`; unmapped OSM surface tags stay under `unmapped` and are never lumped into `unpaved`), `parks` (`{meters, share}`), and optional `character` (non-car routes when `.char` or `.areas` is loaded: `{vibrant, indie, nightlife, food, culture, waterfront}` each `{meters, share, intensity}`, optional `custom` map, and up to 5 named `highlights[]` `{street, from, to, length, themes, places?}` remapped across simplification and `parkNames`). |
| `explanation` | Only when `explain: true`. Cost-model evaluation of the returned route derived directly from the active profile's metric: `physicalDuration` (s), `generalizedCost` (modeled cost seconds), `totalPenalty` (`generalizedCost - physicalDuration`), `factors` (`roadClass`, `busyness`, `character`, `infra`, `crossings`, `turns`, `hills`, `parksAndVibrant`, `detour`, `modifiers`, `avoid` — positive for penalties, negative for bonuses, summing to `totalPenalty` to within `0.1 s`), and `topStretches[]` (up to five highest-penalty stretches with `street`, `roadClass`, `traffic`, `infra`, `from`, `to`, `distance`, `duration`, `generalizedCost`, `penaltySeconds`, `primaryFactor`). |
| `budget` | Only when `budget` was requested: `{optimize, relativeTo, baselineDuration, budgetDuration, extraDuration, objectiveScore, baselineObjectiveScore, metrics, evaluated, frontierSize}` reporting the baseline duration, time spent within budget, normalized `0..=100` objective score (higher is better), and measured objective-specific `metrics`. |
| `baselineComparison` | Only when `budget` was requested with `compareBaseline: true` (default): structured `RouteComparison` (same shape as `/v1/compare`'s `comparison`) measuring how the chosen budgeted route differs from the `relativeTo` baseline, with divergence corridor spans pinned before geometry simplification. |
| `alternatives` | Only when `alternatives` was requested (`true` or an object). Array of 0 to `count` distinct alternative routes ordered by generalized cost ([Alternative routes](#alternative-routes)). Each entry has the route payload (`distance`, `duration`, `ascent`, `descent`, `geometry`, and the requested `steps`, `classes`, `infra`, `crossings`, `summary`, `explanation`, `areas`, `parks`, `liberties`, `avoid`, omitting top-level `attribution`, `meta`, `profile`, `refs`) plus `comparison` comparing the primary route (`baseline`) against that alternative (`candidate`). |

### Alternative routes

Pass `alternatives: true` (defaults) or an options object on a 2-stop `POST /v1/route` request across `bike`, `walk` (with `sides: true` or `false`), and `car` (`fastest`, `no-highways`, `fewer-turns`, `blank`, or custom preferences):

```json
{
  "waypoints": [[-90.2640, 38.6095], [-90.2425, 38.6032]],
  "mode": "bike",
  "profile": "safer",
  "alternatives": {
    "count": 3,
    "maxExtraDuration": 300,
    "maxStretch": 1.35,
    "maxOverlap": 0.75
  }
}
```

| Field | Means | Default | Limits |
|---|---|---|---|
| `count` | Maximum number of alternative routes returned in `alternatives[]` in addition to the primary route (up to 4 routes total). | `2` | integer `1` to `3` |
| `maxExtraDuration` | Optional maximum extra duration in seconds above the primary route's duration. When omitted, duration is bounded by `maxStretch`. | none | finite `>= 0` |
| `maxStretch` | Maximum ratio of an alternative's true generalized cost and true duration relative to the primary route. | `1.35` | `1.0` to `2.0` |
| `maxOverlap` | Maximum shared-distance fraction against the primary route AND against every earlier accepted alternative. | `0.75` | `0.05` to `0.95` |

- **Honest cardinality:** the engine returns fewer than `count` alternatives — or `[]` — whenever no genuinely distinct, loop-free corridor fits within `maxStretch`, `maxExtraDuration`, and `maxOverlap` (such as a single bridge crossing).
- **True unpenalized metrics:** every alternative's `duration`, `distance`, `ascent`, `descent`, `steps`, `crossings`, `summary`, and `explanation` (when `explain: true`) are computed strictly under the active unpenalized profile, honoring `hard: true` avoid exclusions, soft avoid penalties, waypoint `heading`, and the request's shared work budget (`car::REQUEST_WORK` on drives).
- **Paired comparisons:** each alternative carries a `comparison` (`RouteComparison`, the same schema as `POST /v1/compare`) comparing `baseline = primary` against `candidate = alternative`, with `delta` reconciled directly against `alternative.summary - primary.summary` and every divergence's `baselineSpan` and `candidateSpan` pinned before geometry simplification.
- **Refusals (`400 bad_request`):** explicit `alternatives: null` or `null` inside any field, unknown keys, out-of-range values, combining `alternatives` with `budget`, combining `alternatives` with `passPlaces`, combining `alternatives` with `pass: true` pass-by waypoints, or requesting `alternatives` with more than 2 waypoints. Sending `alternatives: false` or omitting it leaves the response unchanged (no `alternatives` key).
- **Caching:** include `alternatives` in cache keys whenever set.

With `cues`, a turn step can carry `ordinal` and `landmark`, and its `text` says them where its way has no name ([Cues](#cues-which-opening-and-whats-at-the-corner)).

With `parkNames: true`, park boundaries are intersected with the returned simplified
line, not inferred from a step or a stretch's park flag. Boundary points are added
to `geometry.coordinates` at seven decimal places (about a centimetre), or quantized
to the requested polyline precision (`1e5` or `1e6`) when `geometry` is `"polyline"`
or `"polyline6"`; existing coordinates retain their normal precision. Every existing
step, class, infrastructure, crossing, liberty and pass-by index is remapped to the
expanded line. Route choice, distance, time and instruction text are unchanged. The
ordinary line is already simplified to 1 m and rounded to five decimals, so these are
spans of that line, not a claim about survey precision. Each leg uses its own map;
gaps between maps supply no park name.

Park names arrive through the optional `parks` section of `<graph>.areas` when
`sidewinder areas` next runs for a region. Old graphs and sidecars load unchanged
and return `[]`; no immediate graph rebuild is required. Removing this optional
section or rolling back the binary restores the old behavior. No engine version
bump accompanies this opt-in addition; default answers remain unchanged.

With `rampCrossings: true`, `crossings` also includes motorways and motorway links at grade: the same geometric ruler, with highway bridges excluded, plus model-priced junction mouths (including the chosen side of a walk). A shared junction at the end of a bridge still counts when the model charges it; the bridge exclusion applies to geometric intersections. Each ramp crossing is its own entry: hits are merged only when they are the same ramp way crossed within 2 m in the same direction, so two ramps a few metres apart, or an off-ramp and the next on-ramp, stay separate. `light` and `stop` follow the usual rules for each entry (a signal, or a stop, within 25 m), so two mouths closer than 25 m can share a light or an all-way stop that belongs to one of them; a model-priced mouth takes its own junction's light and stop over the ruler's. The route, its instructions and its ordinary street crossings keep their rules. A geometric hit can be listed without a model charge: the line can cross a ramp without sharing a routing junction, and signalized walking crossings cost zero. Each ramp crossing carries `class` (`motorway`, or `motorway_link` for a ramp), `lanes` and `maxspeed` too, beside `road`, `ref` and `ramp`.

Each additional entry keeps `index`, `coord`, `street`, `light`, `kind` and optional `stop`, and adds:

| Field | Means |
|---|---|
| `road` | `"ramp"` for a `motorway_link`, `"motorway"` for a motorway at grade. Absent on ordinary entries. |
| `ref` | The ramp's own number, else an unambiguous motorway number reached by following motorway links (at most 16 hops and 128 stretches). Absent when missing, conflicting or beyond that bound. A motorway's own `ref` is used directly. |
| `ramp` | `"on"` toward a motorway, `"off"` away from one, only where retained explicit one-way facts and the connected motorway settle it. Absent otherwise. Maps built before these direction facts were retained omit it until rebuilt. |
| `street` | The ramp's name, or `""`; its number stays in `ref`. |

A ramp meter (`traffic_signals=ramp_meter`) is not a light for riders. Without the flag, route and annotate answers keep their previous fields and values, apart from elapsed time as usual. No engine version change is needed for this opt-in addition.

Where traffic drives on the left (the UK, Japan, India, Australia and about 70 other countries and territories), routes keep their side of the road: a painted lane on the left of a two-way street carries traffic along it, and the right turn is the one across traffic. Steps, signs and roundabout exits read the same either side: they come from the route's geometry. Maps built before 2026-10-15 read every country as driving on the right.

Maps also apply national access rules where a way's own tags don't say: in England and Wales, a public footpath is closed to bikes (pushing too) and bridleways and restricted byways may be ridden; in Japan, a cycleway is for bikes only; in Austria, Belgium, Croatia, Denmark, France, Hungary, Slovakia and Switzerland, a trunk road is an expressway, closed to bikes and walkers. Everywhere else, and in the US, access follows standard OSM access rules ([TAGS.md](TAGS.md)).

Ferry boarding says "Take the ferry <name>" (or "Take the ferry" when unnamed), maneuver `ferry`; landing says "Leave the ferry", with the next street when named, and `continue`. A continuous crossing is one step even when its mapped line bends or spans several ways; its distance, time and coordinate interval cover the crossing, and its `roadClass` (in the step and in `classes`) is `ferry`.

Since 0.22.4, a run of short unnamed footways through a tagged crosswalk and its islands can read as one step: `"Cross Avenida Paseo de la Reforma"`. Its `street` and `crosses` name the road crossed, and its distance, time and coordinate interval cover all merged pieces, including short approaches and island links. Each original instruction and map stretch must be under 40 m, the whole run at most 120 m, and the crossing must identify one named road. Long footways, conflicting road names and backward legs are not combined. The instruction after the last crosswalk stays separate. The maneuver describes the net direction from the approach (`continue` straight across, otherwise the corresponding turn); no new maneuver is added. Former step boundaries remain geometry anchors, so merging steps does not change `geometry.coordinates`, crossings, route distance or time. Single crosswalks keep the existing wording unless merged.

### Stops given by ref

A stop (the start, the end or one between) can be given by an id instead of a point: `{"ref": id}`. The route then starts or stops where a trip to what the id names ends, in the route's own mode and profile (custom preferences, modifiers and `sides` included): on its own street where the server knows it, so a route to a house ends in front of it, not in the alley behind, on the cross street at a corner lot or on its driveway, though any of those may be nearer. A client that let someone pick a result can route to it without carrying its point.

```json
{"waypoints": [[-90.2432, 38.6036], {"ref": "statue-off-the-way"}], "mode": "walk"}
```

What an id can name depends on the server: its **ref source**. On a server run on the engine alone it's the places file, if there is one (`serve --place-list`: a feature's `id`; [A places file](#a-places-file-serve---place-list)). A binary built on the engine can add its own (`RefSource`): a geocoder's addresses, streets and places, say. A server with no ref source refuses a ref: 400, "This server can't look up a stop's ref: send the stop's point."

| Field | Means |
|---|---|
| `ref` | An id of 1 to 128 characters, as the server's ref source gave it. |
| `pass` | Optional, and only `false`: a ref is a stop, never a pass-by point (those take `place`, [Pass-by points](#pass-by-points)). |

**Where it ends.** The nearest stretch of its street within 150 m that the mode can start or end on (as `/v1/route` places its points: never a motorway; by bike or on foot never a trunk road or a tunnel; never a small island), its street told as the source reads names (an unnamed path counts as the street it runs beside, so on foot it's often the sidewalk); with no street named, or none of it within 150 m, the nearest way the mode can use, as a point there would. The point is one the route's own snap keeps, on the map of the leg that arrives at it (the first stop's, of the leg that leaves it), so the route ends exactly there (unless its end is moved off an island of the map, as any point's is: then the line shows where it went). A request's refs are looked up together, before anything is planned, and not at all when it has too few or too many points.

**The answer** gains `refs`, one entry per stop given by ref, in waypoint order:

```json
"refs": [{"waypoint": 1, "ref": "statue-off-the-way", "type": "place", "name": "Statue Off The Way", "label": "Statue Off The Way",
          "point": [-90.25291, 38.60585],
          "access": {"point": [-90.25291024391134, 38.605848431138874], "street": null, "distance": 0.2}}]
```

| Field | Means |
|---|---|
| `waypoint`, `ref` | The stop's index in the request's `waypoints`, and its ref. |
| `type`, `name`, `label` | What it is (`address`, `street`, `place`, as the source says), its own line ("4100 Manchester Ave"), and one line to show ("4100 Manchester Ave, St. Louis, MO 63110"): a client can say "to 4100 Manchester Ave". |
| `point` | Where it is, `[lng, lat]`. |
| `access` | Where the route starts or stops for it: `point`, on the road map; `street`, the street that's on as the map names it (null when unnamed); `distance`, metres from `point`, to a tenth. |

`meta` lists what the source read beside the maps (a places file's `meta.places`; another source's snapshots and versions under their own names, each once), and `attribution` adds the source's credits, each once. A cache key for such a route takes every `builtAt` and version in `meta`, not only the maps': a new index can resolve an id differently. Steps, `passes`, `passPlaces` and the rest describe the route as for a point: a stop given by ref still gets its "Waypoint" step. `meta.ms` counts the lookups.

**Refused**, each before any search:

| Status | Code | When |
|---|---|---|
| 400 | `bad_request` | A ref that isn't 1 to 128 characters ("ref is an id of 1 to 128 characters."), one sent with a `point` or any other field ("a stop given by ref takes nothing else: send its point or its ref, not both."), with `pass: true`, a server with no ref source, or an id the source can't read (its words) |
| 403 | `not_in_plan` | The source says the id needs a feature the key's plan leaves out, checked with the request's other gates before anything is looked up |
| 422 | `unknown_ref` | Nothing has that id ("There's nothing with waypoint 1's ref: look it up again."), or what it named has gone ("What waypoint 1's ref named has gone: look it up again.") |
| 422 | `no_trip_end` | It names an area or a postcode, whose point is a centre: "Waypoint 1's ref is a postcode, not somewhere a trip ends: send a point in it." |
| 422 | `not_near` | Nothing the trip can use within 500 m of it: "What waypoint 1's ref names isn't near a street or path this trip can use." |
| 422 | `off_map` | Off every map, or a drive on a map without driving, as for a point there |
| 503 | `busy`, `unavailable` | The source couldn't answer in time (`busy`, with `reason: "lookup"` so a client can tell it from a full routing queue's `reason: "queue"` and retry with points), or has nothing loaded (`unavailable`) |

A drive's refs are checked like its points: a key that can't drive is refused before any lookup. Without `ref`, a request answers byte for byte as it did, errors included. Not yet on `/v1/loop`, `/v1/matrix`, `/v1/isochrone` or `/v1/journey`: their points are points.

### Passing places worth seeing

With `passPlaces`, a route goes a little out of its way to pass a few places worth seeing, chosen by the engine from its place source (such as `serve --place-list` from `sidewinder extract-places`), and says which:

```json
{"waypoints": [[-87.7068, 41.9294], [-87.6226, 41.8826]],
 "mode": "bike", "profile": "explore",
 "passPlaces": {"filter": {"tags": ["sight", "history_and_landmarks"], "excludeTags": ["chain"]}}}
```

The engine plans the route as asked first, without places: the **plain route**, exactly the answer the request would have without `passPlaces`. Then it finds the places along it, within `corridor`, that pass the `filter` below (and `only`, if sent). A place within `within` of the trip's start, any stop or its end (for an outline, within `within` of its edge, not merely inside it) is not planned past and doesn't count toward `max`, though it is still named as passed when the answered line comes within `within` of it; any other place within `within` of the plain route's line is **passed anyway** and costs nothing. It prices the best few of the others (at most 6), each alone, with a pass-by search past it under the route's own profile, and picks the set of at most `max` places, at least 180 m apart along the line, whose extra times add up to no more than the budget, with the most worth less half a point for every extra minute (a place's worth is the highest of its `sightseeing`, `offbeat` and `quality`). So a place is only bent toward if it's clearly better than one passed anyway: a 5-minute detour costs 2.5 points of worth. The route is planned past every picked place as pass-by points: no stop, no step, no turning back.

Then the route is checked as the client will see it: its time over the plain route within the budget; with `busyGuard`, no more than 25 m more on busy streets (`classes` traffic `busy`) and no more unsignalized busy crossings (the warning rule under `crossings`, above) than the plain route; and, on every trip, no spur the plain route hasn't got (a stretch of 25 m or more ridden both ways within 6 m, which pass-by points alone don't rule out: out along a service road and back on the sidewalk beside it). A failed check lets go of one planned place (over the budget, the one with the least worth for its time; otherwise the one nearest along the line to the cause) and plans again, twice at most; then the answer is the plain route.

When no place qualifies, none fits the budget, every one fails a check, or no places index covers the trip's start, the answer is the plain route, unchanged but for `passPlaces` and `meta`. A request with `passPlaces` answers wherever the same request without it does, and fails only where it fails. It works on every bike and walk profile, built-in or custom.

| Field | Means | Default | Limits |
|---|---|---|---|
| `filter` | Which places qualify ([below](#which-places-the-filter)). Tags the source doesn't know are listed in the answer's `unknown`; only unknown tags means no place qualifies, never an unfiltered pick. | `{"tags": ["sight", "offbeat"]}`; `{}` (every place) when `only` is set | |
| `exclude` | Place ids (and any aliases resolved by a custom `PlaceSource`) never to pick: places already seen, or "try another". | `[]` | up to 500 ids of 1 to 128 characters |
| `only` | Optional list of place ids (1.7.0): pass only these places and no others. The default filter doesn't apply when `only` is given (a `filter` sent, `exclude`, `max`, `within`, spacing and the guard still do). Useful for keeping a trip inside a chosen cluster whatever the place source's usual corridor cap. | absent | 1 to 100 ids of 1 to 128 characters (empty list is 400) |
| `max` | The most places the answer picks, **counting places the plain route passes anyway**, and **not counting places within `within` of the start, a stop or the end** (1.7.0; for an outline, within `within` of its edge — those aren't planned past and don't take a `max` slot, though they are still named as passed when the line passes within `within` of them). | 3 | a whole number, 1 to 5 |
| `maxExtraDuration` | The time budget, seconds: how much longer than the plain route the route past places may be. | 300 | 0 to 1,800 |
| `maxExtraShare` | The budget as a share of the plain route's `duration`. The budget is the greater of the two, never more than 1,800 s; send `0` in one to use only the other. | 0.15 | 0 to 1 |
| `within` | How near the route's line must come to a place, metres, as a pass-by point's `within`. A place with an outline in the place source (a park, a campus) is measured to its edge, and riding through it counts. | 40 | 10 to 200 |
| `corridor` | How far from the plain route's line a place can be to be considered, metres. | 400 by bike, 200 on foot | 50 to 1,000 |
| `busyGuard` | Keep a place only if passing it adds no riding on busy streets (25 m at most) and no unsignalized busy crossing. | `true` by bike, `false` on foot | |
| `openAt` | Optional local wall-clock timestamp (`YYYY-MM-DDTHH:MM` or `YYYY-MM-DDTHH:MM:SS`, no UTC offset or `Z`) forwarded to the place source for opening-hours filtering. The [GeoJSON file source](#a-places-file-serve---place-list) treats all hours as unknown. | absent | valid local calendar date and time |
| `openFilter` | Opening-hours matching policy when `openAt` is set: `"open"` (known open only) or `"openOrUnknown"` (known open or unknown hours). Refused (`400`) without `openAt`. | `"openOrUnknown"` | `"open"` or `"openOrUnknown"` |

- `passPlaces` doesn't mix with pass-by waypoints: the engine picks the pass-by points itself. Stops do: a trip with several stops gets one budget and one `max` for the whole trip, each place passed on the leg it's nearest.
- Not for drives.
- An unknown field in `passPlaces`, or a field of the wrong type, is refused (400), as everywhere.

#### Which places: the filter

One filter object selects places wherever an endpoint filters them (`passPlaces` on routes and loops, and any custom `PlaceSource` extension):

```json
{"tags": ["cafe", "bakery", "sight"], "excludeTags": ["chain"], "minQuality": 5}
```

| Field | Means | Default | Limits |
|---|---|---|---|
| `tags` | A place qualifies with **any** of them. A category takes in everything under it: `food_and_drink` takes cafes, bakeries and fast food. Empty: any place. | `[]` | up to 64 tags of 1 to 100 characters |
| `excludeTags` | A place with **any** of them never qualifies: `["chain"]` leaves chains out. | `[]` | as `tags` |
| `minQuality`, `minSightseeing`, `minOffbeat` | A place qualifies at this score or more. A place without the score fails it. | none | 0 to 10 |
| `minProminence` | As the others, on `prominence` (uncapped). | none | 0 or more |

Every part must hold: any of `tags`, none of `excludeTags`, and every minimum. The tags are a place's `tags` (rows carry them): its category and every group above it, its own-kind secondary categories and theirs, and four signals, which every source knows: `sight` (a `sightseeing` score at or above the source's threshold), `offbeat` (an `offbeat` score at or above its threshold), `heritage` (a listed or protected place) and `chain`. A places file's vocabulary is the tags its features carry; a custom `PlaceSource` can expose its own tag vocabulary.

**The answer** is the route past the places (or the plain route), as any route answer, with `meta.places` (the places index consulted: `[{region, builtAt}]`, or `[]` when none covers the trip's start), the places' credits added to `attribution` (each credit once), and:

```json
"passPlaces": {
  "places": [
    {"id": "p3sj83h49729m", "name": "Kinzie Street railroad bridge", "category": "bridge",
     "tags": ["bridge", "heritage", "history_and_landmarks", "sight"],
     "point": [-87.63909, 41.88851], "sightseeing": 9.0, "offbeat": null, "quality": 6.0, ...,
     "planned": false, "at": 8569, "off": 27, "side": "right", "index": 140},
    {"id": "pyzm2vgx1anyz", "name": "Chicago Theatre", "category": "theater",
     "tags": ["arts_and_culture", "heritage", "sight", "theater"],
     "point": [-87.62739, 41.88536], "sightseeing": 8.8, "offbeat": null, "quality": 10.0, ...,
     "planned": true, "at": 10135, "off": 34, "side": "right", "index": 202, "extraDuration": 31}
  ],
  "dropped": [],
  "extraDuration": 31,
  "budget": 437,
  "plain": {"distance": 10805, "duration": 2912},
  "unknown": []
}
```

| Field | Means |
|---|---|
| `places` | The places the route passes, at most `max` (plus any within `within` of the start, a stop or the end that the answered line passes), in the order it passes them. Each is a place-source row (`id`, `name`, `category`, `tags`, `point`, `quality`, `prominence`, `sightseeing`, `offbeat`, `heritage`, `facts` and any extra source fields), with `at`, `off` and `side` measured on the answered route, and: |
| `places[].planned` | `true` when the route was planned past it; `false` when the plain route passed it anyway. |
| `places[].at`, `off`, `side`, `index` | Metres along the route at its closest approach; metres from the place (its outline's edge, where the index has one; 0 inside it) to the line, at most `within`; `left` or `right` of the route there, looking along it; and the index into `geometry.coordinates` nearest that approach. |
| `places[].extraDuration` | Planned places: seconds passing it alone adds to the plain route, rounded. Places together can cost more or less than their sum: the route past them all is checked against the budget. |
| `dropped` | Places the engine picked and then let go, `{id, name, reason}`: `too_costly` (together with the others, over the budget), `unreachable` (no route passes it after the places before it), `busy_streets` or `unlit_crossings` (the guard), `spur` (the route past it rode a stretch out and back), `work` (the request's work ran out while planning past it). Places that simply ranked lower aren't listed. |
| `extraDuration` | Seconds the answered route takes over `plain.duration`, rounded, never below 0; 0 when the answer is the plain route. |
| `budget` | The budget used, seconds. |
| `plain` | `{distance, duration}` of the plain route, so a client can say "1 min longer than Explore alone". |
| `unknown` | The filter's tags the source doesn't know, in request order. |
| `error` | Only when the places index couldn't be read for this request: `unavailable` (none loaded yet) or `busy` (it took over 2 s). The route is the plain one; ask again for places. |

**Work.** The plain route's searches have their own allowances, as without `passPlaces`. Everything else (pricing, planning, re-planning) shares pass-by points' allowance: 5 million settled directions less what the plain route took, never under 1 million, at most half of it for pricing. Run out while pricing, and the places not yet priced aren't considered; run out while planning, and the answer is the plain route, the planned places `dropped` as `work`. `meta.work` counts every search. A request past places costs a few plain searches more: about 1 + 6 + 3 × 3 at the most.

**Caching.** An answer with `passPlaces` also depends on the places index: key it by `meta.places[].builtAt` too (or health's `places[].builtAt` for the region), as places answers are. Nothing changes for requests without it.

**Keeping the same places as the rider goes.** To re-plan mid-trip past the places already picked, send the ones still ahead as pass-by waypoints, each with its id in `place`, and no `passPlaces`:

```json
{"point": [-87.62739, 41.88536], "pass": true, "place": "pyzm2vgx1anyz", "id": "pyzm2vgx1anyz"}
```

That re-plan has no budget and no guard: the rider has already agreed to those places. To pick afresh instead, send `passPlaces` again from where the rider is, with the places already passed in `exclude`.

**Refusals**, beside the route's own:

| Status | Code | Message | When |
|---|---|---|---|
| 400 | `bad_request` | Passing places is for trips by bike and on foot. | `passPlaces` on a drive |
| 400 | `bad_request` | passPlaces picks its own pass-by points: send it without pass-by waypoints. | `passPlaces` with any `pass: true` waypoint |
| 400 | `bad_request` | passPlaces.max is a whole number from 1 to 5. | And `passPlaces.maxExtraDuration is a number of seconds from 0 to 1800.`, `passPlaces.maxExtraShare is a number from 0 to 1.`, `passPlaces.within is a number of metres from 10 to 200.`, `passPlaces.corridor is a number of metres from 50 to 1000.`, `passPlaces.filter.minQuality is a number from 0 to 10.` (and `minSightseeing`, `minOffbeat`), `passPlaces.filter.minProminence is a number of 0 or more.`, `passPlaces.filter.tags is up to 64 tags of 1 to 100 characters.` (and `excludeTags`) |
| 400 | `bad_request` | Places can exclude up to 500 ids. | More than 500 in `exclude` |
| 400 | `bad_request` | passPlaces.only needs at least one id. | Empty `only` list (`passPlaces can list up to 100 ids in only.` past 100) |
| 400 | `bad_request` | Couldn't read that request: ... | An unknown field in `passPlaces` or its `filter`, a field of the wrong type, an `exclude` or `only` id empty or too long |

No places index, no qualifying place and nothing that fits are not errors.

### A places file (`serve --place-list`)

**Opening hours depend on the place source.** The built-in GeoJSON source treats every place’s hours as unknown. With `passPlaces.openAt`, the default `openFilter: "openOrUnknown"` keeps otherwise eligible places. Setting `openFilter: "open"` returns no candidates from this file. To find places known to be open at a given time, use a `PlaceSource` that evaluates opening hours.

`serve --place-list FILE` loads a GeoJSON FeatureCollection of places into memory at startup to power `passPlaces`, pass-by `place` outlines, corner `cues`, and `ref` stops. Use `sidewinder extract-places --pbf region.osm.pbf --out places.geojson` to generate one directly from OpenStreetMap, or author your own GeoJSON file. The file is read and validated once at startup (restart to update); a malformed file prevents startup, naming the file, feature index, `id`, and error (e.g. `feature 7 (id "oak-park"): sightseeing is a number from 0 to 10`). A route can stop at a file's place by its id, `{"ref": id}` ([Stops given by ref](#stops-given-by-ref)): at the nearest way the trip can use (the file names no street), with `meta.places` and the file's credits.

```json
{"type": "FeatureCollection",
 "attribution": [{"source": "my-places", "credit": "My places", "licence": "CC0-1.0"}],
 "features": [
   {"type": "Feature",
    "properties": {"id": "kinzie-bridge", "name": "Kinzie Street railroad bridge", "sightseeing": 9, "quality": 6,
                   "tags": ["history_and_landmarks", "sight"], "category": "bridge"},
    "geometry": {"type": "Point", "coordinates": [-87.63909, 41.88851]}},
   {"type": "Feature",
    "properties": {"id": "millennium-park", "name": "Millennium Park", "sightseeing": 8, "tags": ["park", "sight"]},
    "geometry": {"type": "Polygon", "coordinates": [[[-87.6244, 41.8802], [-87.6208, 41.8802], [-87.6208, 41.8832], [-87.6244, 41.8832], [-87.6244, 41.8802]]]}}]}
```

| Where | Field | Means |
|---|---|---|
| top | `features` | Required. Each is a `Feature` with a `Point`, `Polygon` or `MultiPolygon` geometry (a third coordinate, an altitude, is left out). |
| top | `attribution` | Optional: credits (`source`, `credit` and `licence`, then `url`, `licenceUrl`, `notice` as in [Every answer](#every-answer)), added to the answer once, whenever it names one of the file's places. |
| top | `region`, `builtAt` | Optional strings for `meta.places`' `{region, builtAt}` (a client keys cached answers by `builtAt`): by default `place-list` and the file's modified time. |
| properties | `id` | Required, unique: a string of 1 to 128 characters (a feature's own `id` also serves). It's what `exclude`, `only`, `place` and the answer's rows call the place. |
| properties | `name` | Required: a non-empty string. |
| properties | `quality`, `sightseeing`, `offbeat` | Optional, 0 to 10: the place's scores, as rows carry them and the filter's minimums test them. |
| properties | `prominence` | Optional, 0 or more: how well known it is. |
| properties | `tags` | Optional list of words, 1 to 100 characters each: the place's tags, as the filter tests them, with its `category` added. The file says them all: a place under a group (`arts_and_culture`) carries the group too, and a sight carries `sight` (the default `passPlaces` filter asks for `sight` or `offbeat`), a chain `chain`. A tag no place in the file has, and none of the four signals, is reported in `unknown`. |
| properties | `category` | Optional, 1 to 100 characters: the row's `category`, and one of its tags. |
| properties | `point` | Optional `[lng, lat]` for a polygon: the place's point (the row's `point`). By default the middle of the outline's box. Not for a `Point`. |

A polygon (or multipolygon) is the place's outline: a route is measured to its edge, `off` is 0 inside it, a pass-by point's `place` is passed at its edge, and holes count. Candidates are chosen within `corridor` either side of the line across evenly spaced bins along it, preferring places with a `sightseeing` or `offbeat` score, with the filter applied before binning.

Place rows carry `null` (or `[]`, or `false`) where a file has nothing: `categoryLabel`, `street`, `streetName`, `area`, `confidence` and any score the file leaves out are null, `facts` is `[]`, `chain` and `heritage` say whether the tags hold them, and `category` is the file's (null without one). Nothing about routes or the API changes for a server without `--place-list`.

A file serves `cues`' landmarks too: every place in it can be one, read by its `category` and `tags` (the places index's ids: `convenience`, `police`, `bank`, `post_office`, `pharmacy`, `gas_station`, `supermarket`, `train_station`, `transit_station`, `school`, `university`, `place_of_worship`, `hospital`, `hotel`, `museum`, `town_hall`, `library`, `fire_station`, `department_store`, `shopping_mall`, `cinema`, `theater`; OpenStreetMap's own values for these, such as `fuel` and `townhall`, serve too), a `chain` tag and `quality` ([Cues](#cues-which-opening-and-whats-at-the-corner)).

### Cues: which opening, and what's at the corner

A turn onto a way with no name reads as a direction and a distance: the step is `{"maneuver": "left", "street": "", "text": "Turn left"}`, and a client says "Left in 200 m". Where corners come every 30 to 60 m, as in Tokyo's lanes or a North American alley grid, that isn't much to go on. With `cues`, a turn step can also say which opening it is on its side, and what stands at the corner:

```json
{"waypoints": [[139.7671, 35.6812], [139.7966, 35.6731]],
 "mode": "bike", "profile": "safer",
 "cues": ["ordinal", "landmark"]}
```

| Field | Means |
|---|---|
| `cues` | Optional list, default `[]`: `"ordinal"`, `"landmark"`, or both. Routes, loops and sketches take it, by bike and on foot; not drives. An unknown value is refused (400), as everywhere. |

A left or a right (slight, plain or sharp) gains a field for each cue asked, only where the engine is sure of it:

```json
{"distance": 182.4, "duration": 41, "street": "", "roadClass": "residential", "traffic": "quiet",
 "maneuver": "left", "text": "Take the 2nd left, at FamilyMart", "from": 40, "to": 47,
 "ordinal": {"n": 2, "counts": "streets"},
 "landmark": {"id": "0abcdefghjkm", "name": "FamilyMart", "category": "convenience", "categoryLabel": "Convenience store",
              "chain": true, "point": [139.70321, 35.66172], "distance": 9, "side": "left", "corner": "before"}}
```

| Field | Means |
|---|---|
| `ordinal.n` | The turn is the `n`th opening on its side, 1 to 3, counted from the previous step (or from `after`). |
| `ordinal.counts` | What was counted: `streets` (streets, public alleys and service roads the traveller may go into), or `paths`, for a turn onto a path. |
| `ordinal.after` | Only when the count starts at a named street crossed in the step rather than at the previous step: that street's name. `n` is then 1 or 2. |
| `landmark.id`, `name`, `category`, `categoryLabel`, `chain` | The place, as the places' rows give them (`null` where the source has nothing); the places index's `get` has the rest. |
| `landmark.point` | The place's point. |
| `landmark.distance` | Metres from the junction to the place (to its outline where the source has one), rounded. |
| `landmark.side` | `left` or `right` of the street ridden in on. |
| `landmark.corner` | `before` or `after` the junction, along the street ridden in on. |

Where the way turned onto has no name (`street` is `""` and there's no `crosses`), `text` says the cue: "Take the next left", "Take the 2nd right", "Take the 1st left after Wayne Avenue", "Take the 2nd path on the right", "Turn left at FamilyMart", "Take the 2nd left, at FamilyMart". A turn onto a named street can carry them too (a client may want "the 3rd left, Elm Street"); its `text` keeps the name and doesn't change. `maneuver` still says how sharp the turn is: the count is of every opening on that side, slight or sharp. How a client words the cues is its own: the fields are the cue, `text` one English wording of it.

**How the count is made.** Counted are the openings on the turn's side at the junctions passed since the previous step, plus the one turned into. An opening counts when it looks like a street from the saddle (a road of any class, a public alley or a service road; not a path, sidewalk, crosswalk, driveway or private road), the traveller may go into it (by bike, ride into it that way: a one-way against the rider isn't one to take, though a bike may be pushed there; on foot, any way a walker may use), and it's more than 17° off straight ahead (nearer is a fork, said by a keep). Two arms of one name within 20 m along the route are one street: a divided street's carriageways. A turn onto a path counts paths instead ("the 2nd path on the right"), by the same rules. The profile's dislikes don't matter: a rider sees the busy street they're kept off as plainly as a quiet one. The count is given only when it's sure:

- at most the 3rd: past that, riders lose count;
- no second opening of the counted kind on that side at the turn's own junction (a slight and a sharp left together);
- the same number counting every opening seen, one-ways against the rider included: where a no-entry street sits between, a rider might count it or not;
- not along a mapped sidewalk, crosswalk or path beside a street, anywhere in the step: there the side streets meet the street, not the route, and a count of the route's junctions can say "1st" for the 4th street.

Where the count from the previous step fails, it starts at the last named street crossed in the step instead, at most the 2nd, by the same rules (`after`). Otherwise there's no `ordinal`.

**How a landmark is picked.** From one read of the places along the route, within 25 m of its line: the places index, or a places file ([A places file](#a-places-file-serve---place-list)). A place is a corner's landmark when it's:

- within 25 m of the junction, measured to its outline where it has one; never one the junction is inside (a park, a campus: it's on every side);
- clear of the other corners: none within 40 m of it, among the previous step's junction, the corners passed since, and those straight on past the turn within 70 m (a corner is a junction of three or more streets, alleys, service roads or paths). In a grid of short blocks a shop near two corners marks neither;
- not the sign of a place passed earlier in the step (the same name, or two branches of one chain: "at the 7-Eleven" would stop a rider a block early);
- seen from the street, as best the data can say: a kind known by its sign or its building (a convenience store, the police, a bank, a post office, a pharmacy, a petrol station, a supermarket, a station, a school or university, a place of worship, a hospital, a hotel, a museum, a town hall, a library, a fire station, a department store or mall, a cinema or theatre), or any chain of a kind the source knows, whose sign is the same everywhere (a chain of no known kind could be an office upstairs); never a car park, an ATM, a share dock or a charger; open; and of `quality` 2 or more where the source has quality.

Of several, a kind with a sign before a chain, then the turn's side of the street before the other, then before the junction before after it, then the more prominent (where the source has `prominence`), then the nearer. When unsure there's none: a wrong corner is worse than no landmark. What the data can't say: whether a shop is on the ground floor, whether its sign faces the street, and whether it's still there; a landmark is as fresh as the places it came from.

**The answer**, with `landmark` asked, has `meta.places` (the places snapshot read, `[{region, builtAt}]`; `[]` when the server has no places, none cover the trip's start, or the trip has no turn to look at) and the credits of the places named in `attribution`, each once. Where the places couldn't be read, `meta.placesError` says why (`busy`, past the places' deadline; `unavailable`, none loaded yet), and no step has a landmark: ask again for them. A server without places gives ordinals only; that's not an error.

**Cost.** An ordinal reads the arms at the junctions the route passes, as the instructions already do: tens of microseconds a route. A landmark costs one read of the places along the route per request (two when a dense route hits the read cap and has a candidate landmark): from a city places file, typically 0.3 to 1.2 ms for a 1–10 km trip.

**Caching.** A request without `cues` answers as before, byte for byte but for `meta.ms` and `meta.version`. An answer with `landmark` also depends on the places: key it by `meta.places[].builtAt` too, as for `passPlaces`.

**Refusals**, beside the endpoint's own:

| Status | Code | Message | When |
|---|---|---|---|
| 400 | `bad_request` | Cues are for trips by bike and on foot. | `cues` on a drive, unless it's empty |
| 400 | `bad_request` | Couldn't read that request: ... | A cue other than `ordinal` and `landmark`, or `cues` not a list |


### Maneuvers

A step's `maneuver`, one name for each kind of step:

| `maneuver` | Means |
|---|---|
| `continue` | Continue: the first step, where the street's name changes, and leaving a ferry |
| `slightLeft`, `left`, `sharpLeft` | Slight left, left, sharp left |
| `slightRight`, `right`, `sharpRight` | Slight right, right, sharp right |
| `keepLeft`, `keepRight` | Keep left, keep right |
| `ferry` | Take the ferry |
| `arrive` | Arrive: the last step, with `from` and `to` both the last point |
| `waypoint` | A stop on the way: one per stop between the first and last, in order, with `from` and `to` both the point where the route passes it. Its text is "Waypoint 1", "Waypoint 2" and so on, counting stops (pass-by points get no step) |
| `roundabout` | A roundabout. The text always names the exit: "At roundabout, take exit 2 onto Center Cross Drive" |
| `uTurn` | A U-turn: turning back along the same street, at a stop on a dead end for example |
| `uTurnLeft`, `uTurnRight` | A U-turn made as two turns within 35 m onto the same street, to the left or the right |

Maneuvers map one for one to numeric sign codes: `continue` 0, `slightLeft` -1, `left` -2, `sharpLeft` -3, `slightRight` 1, `right` 2, `sharpRight` 3, `keepLeft` -7, `keepRight` 7, `arrive` 4, `waypoint` 5, `roundabout` 6, `uTurn` -98, `uTurnLeft` -8, `uTurnRight` 8, `ferry` 9.

**Road classes** are: motorway, trunk, primary, secondary, tertiary, residential, unclassified, service, road, track, bridleway, steps, cycleway, path, living_street, footway, pedestrian, platform, corridor and other. A link (`primary_link`) counts as its road.

Chill and Explore walks keep further from busy streets. Explore favours parks
and curbs long detours for vibrant blocks. Both retain the fixed cost for an unsignalized busy crossing;
Direct is unchanged.
Walking parameters cannot be supplied over HTTP. For local experiments,
`sidewinder serve --walk-params FILE` reads fixed settings at startup and requires a
loopback IP.

Bike routes, including Scofflaw, obey supported unconditional `no_*` and `only_*` restrictions through one or more via ways in newly built graphs. A rider entering the same street from elsewhere keeps their legal exits. Walkers ignore these bans, as they ignore via-node bans; `except=bicycle` exempts bikes. Ambiguous connections, missing ways and conditional or on-red restrictions are counted and skipped at build time. Older graphs load as before and gain via-way restrictions when rebuilt. Each requested leg starts with no earlier turn history, so a waypoint placed inside a restricted sequence breaks that history.

New maps also apply whole-day access conditions at their UTC build date:
`access:conditional`, `vehicle:conditional` for bikes, and `bicycle:conditional`
or `foot:conditional` for that traveller. Dated closures apply to Scofflaw too.
A more specific permission takes precedence; outside an active date range the
ordinary access tags apply. Supported forms include `2026 Oct 01-2026 Dec 15`,
`Nov 15-Apr 30` and `Oct-Jun`. Weekdays, clock times, holidays and conditions
the builder cannot fully read are left unevaluated. They do not close a road
for the whole life of the map. There is no departure-time request field.

These are map-build decisions, not live closures: a closure starting or ending
after the build takes effect on the next rebuild. The graph metadata records
`access_date`; `osmAsOf` remains the source data's age. Existing maps need a
rebuild. `highway=construction` and `highway=proposed` stay out; a separate
`construction=*` on an ordinary road does not itself close it.

**Notes on the answer:**

- `traffic` reads each OpenStreetMap way's road class, posted speed and lanes. A turn-lane flare can therefore count.
- Unnamed sidewalks and crosswalks are named from the map: a sidewalk or sidepath takes the name of the street it runs beside, and a crosswalk the street it crosses.
- Elevation comes from Copernicus GLO-30 (about 30 m) in towns and cities and GLO-90 (about 90 m) in open country, lowered toward the ground and smoothed. Internal health's `maps[].elevation` says which.

**Errors** (the codes are in [Errors](#errors) above):

| Status | Code | Message | When |
|---|---|---|---|
| 400 | `bad_request` | A route needs a start and a finish. | Fewer than 2 waypoints |
| 400 | `bad_request` | Routing works with up to 30 points at a time. | More than 30 |
| 400 | `bad_request` | A point is off the map. | Not a `[lng, lat]` on Earth |
| 400 | `bad_request` | A route starts and finishes at stops: the first and last waypoints can't be pass-by points. | A pass-by point first or last |
| 400 | `bad_request` | A route can pass up to 10 points. | More than 10 pass-by points |
| 400 | `bad_request` | within is a number of metres from 10 to 200. | Also `maxExtraDuration is a number of seconds from 0 to 3600.` and `A pass-by point's id is at most 64 characters.` |
| 400 | `bad_request` | within, maxExtraDuration and id are for pass-by points: send them with pass: true. | One of them on a stop |
| 400 | `bad_request` | Pass-by points are for trips by bike and on foot. | A drive with a pass-by point |
| 400 | `bad_request` | There's no profile called scenic for bikes. | And the street choice's other refusals ([Refusals](#refusals)) |
| 400 | `bad_request` | Couldn't read that request: ... | Not JSON, a field of the wrong type, or an interrupted upload ("the upload stopped.") |
| 401 | `unauthorized` | That needs a key. | No key, or a wrong one, on a server with keys; multiple Authorization headers |
| 403 | `not_in_plan` | Your plan doesn't include Isochrones. | A plan from an admission extension leaves out a feature the request uses; `feature` holds its id: `transit`, `bike_share`, `isochrone`, `matrix`, `loop`, `sketch`, `annotate`, `detours`, `pass_by`, `pass_places`, `preferences`, `modifiers`, `long_trips`, `customize` or `driving`. Counted as the rejection `not_in_plan` in usage, and not spent. Store and environment keys never get it |
| 405 | `method_not_allowed` | Couldn't read that request: use POST for this request. | Another method than POST |
| 408 | `timeout` | The request took too long to arrive. | Upload took more than 15 seconds from headers arriving |
| 413 | `too_large` | Requests can be up to 1 MB. | The request body is over 1 MB (1,048,576 bytes) |
| 422 | `off_map` | There's no map there yet. | A waypoint outside the map's coverage (see `/v1/health`) |
| 422 | `not_near` | One of those points isn't near a street or path. Try moving it. | On the map, but nothing the trip can use within 500 m. Points never snap to motorways, trunk roads, tunnels or ferries, or to islands of under 200 stretches |
| 422 | `no_route` | There's no way through between those points. | The two can't be joined, even with an end moved off an island (below) |
| 422 | `search_exhausted` | That's too far to plan by bike. ("on foot" for walks) | A route search reached 8 million settled directions, or all searches for one leg together reached 64 million |
| 422 | `disconnected_maps` | The route can't go on from that stop: two regions' streets are more than 50 m apart there. Try moving the stop. | Consecutive legs snap more than 50 m apart on different maps |
| 429 | `rate_limited` | You're sending requests too quickly. Try again shortly. | Client plan limit, or a pool an admission extension adds, full; `Retry-After` is always present. Daily quota: “You've reached today's request limit. Try again after midnight UTC.” Concurrency: “You have too many requests running. Try again in a second.” |
| 429 | `monthly_limit` | You've reached this month's request limit. It resets on the 1st at 00:00 UTC. | A plan from an admission extension with a monthly limit that refuses past it, checked before the daily quota; `Retry-After` is the seconds until 00:00 UTC on the 1st (up to 2,678,400). Counted as the rejection `monthly_limit` in usage, and not spent. Store and environment keys never get it |
| 503 | `busy` | Routing is busy right now. Try again in a minute. (or the ref source's words) | `reason: "queue"` when twice the worker count is already uploading, parsing or waiting, or no worker came free within 5 s after upload (including parsing and an isochrone's slot wait; one worker per hardware thread); `reason: "lookup"` when looking up a stop's `ref` timed out or its source was busy |
| 500 | `internal` | Couldn't get a route. Try again in a moment. | A fault in the server |

### Scofflaw

`"mode": "bike", "profile": "scofflaw"` asks for a ride-anywhere route, for group rides and track bikes. It rides like Direct, with these as well, each priced per metre by a parameter of Sidewinder's model, so a route takes one only when it saves real distance:

| Kind | What | Sidewinder's parameter |
|---|---|---|
| `wrong_way` | Against a one-way, on a quiet street | `alleycat_wrong_way` |
| `footway` | Footways, sidewalks and paths bikes aren't allowed on (`bicycle=no` included) | `alleycat_footway` |
| `alley` | Public alleys (`service=alley`) | `alleycat_alley` |
| `private` | `access=private` service roads, not driveways; and, on maps with private streets' facts (above), private streets and streets behind private gates, outside the estates the leg starts or ends in | `alleycat_private` |
| `pedestrian` | Pedestrian streets | `alleycat_pedestrian` |
| `stairs` | Short stairs, as any bike route may push up them | none: flagged only |

Still refused: wrong-way on moderate or busy streets, motorways, `access=no` (other than on service roads), driveways, and anything closed to everyone. Turn restrictions are kept. The answer is a normal route plus `liberties`. The `hills` and `alleys` preferences apply (`alleys` scales its alley price); the `newRider` and `cargo` modifiers don't. Detours, matrix, isochrone and annotate take Scofflaw too; loops and sketches don't.


## POST /v1/compare

Plans two route specs (`baseline` and `candidate`) over shared `waypoints`,
reusing map selection and snaps when compatible, and returns both routes
beside a structured `comparison` of their measured differences and divergent
corridors.

```json
{
  "waypoints": [[-90.2595, 38.6076], [-90.2470, 38.6052]],
  "baseline": {"mode": "bike", "profile": "direct"},
  "candidate": {"mode": "bike", "profile": "safer"}
}
```

| Field | Means |
|---|---|
| `waypoints` | Required. 2 to 30 waypoints (coordinates, pass-by objects, or `ref` stops), shared by both specs. |
| `baseline`, `candidate` | Required objects. Each takes the street choice (`mode`, `profile`, `preferences`, `modifiers`) plus optional `character`, `sides`, and `avoid`. Unknown fields at the top level or inside either spec answer `400 bad_request`. |
| `geometry`, `steps`, `classes`, `infra`, `crossings`, `summary`, `explain`, `rampCrossings`, `parkNames`, `cues` | Optional formatting toggles applied to both returned routes, with the same defaults and validation as `/v1/route`. |

If either spec uses `mode: "car"`, the request enforces the driving gate and
uses the driving concurrency pool. Feature gates (`preferences`, `modifiers`,
`pass_by`, `long_trips`, `driving`) are checked across both specs.

**The answer** returns `{baseline, candidate, comparison, attribution, meta}` (plus top-level `refs` when `waypoints` includes `{"ref": id}` stops and both specs resolve them identically):

- `baseline` and `candidate`: each shaped like a `/v1/route` response (with its own `profile`, `summary` unless `summary: false`, `explanation` when `explain: true`, and `refs` when `ref` stops were sent), except `attribution` and `meta` are hoisted to the top level rather than repeated on each route. When `baseline` and `candidate` use different modes or access profiles, `{"ref": id}` stops are resolved independently per spec so each route receives its own mode's access snap (and top-level `refs` is omitted because the two routes carry distinct access entries).
- `comparison`:
  - `sharedDistance` (m) and `sharedShare` (`0..=1`): length and share of stretches travelled in common.
  - `delta`: measured `candidate - baseline` totals reconciling directly against `candidate.summary - baseline.summary`: `distance`, `duration`, `ascent`, `descent`, `turns`, `busyMeters`, `protectedMeters`, `pathMeters`, `unprotectedBusyMeters`, `unsignalizedBusyCrossings`, `unsignalizedCrossings`, `signalizedCrossings`, `parkMeters`, and optional `character` (`{cultureMeters, foodMeters, indieMeters, nightlifeMeters, vibrantMeters, waterfrontMeters}`). Note that `divergences[]` isolates corridor differences where the two routes depart and rejoin, while top-level `delta` also captures mode, speed, or classification differences along shared stretches (e.g. bike vs. walk on the same street).
  - `divergences[]`: each corridor where `candidate` departs from `baseline` and rejoins, reporting `startCoord`, `endCoord`, `baselineSpan` (`[from, to]` on `baseline`'s geometry), `candidateSpan` (`[from, to]` on `candidate`'s geometry), `baselineStreets`, `candidateStreets`, optional `character` (`CharacterDelta`), and exact measured deltas (`durationDelta`, `distanceDelta`, `busyMetersDelta`, `unprotectedBusyDelta`, `unsignalizedCrossingsDelta`, `signalizedCrossingsDelta`, `parkMetersDelta`, `ascentDelta`).
- `attribution` and `meta`: combined credits (including any `ref` or landmark source credits), maps, lookup/routing timing (`meta.ms`), and total `work` across both routes.


## POST /v1/tradeoffs

Sweeps an **approximate Pareto frontier** trading travel time against a chosen
objective (`comfort`, `scenic`, `vibrant`, `indie`, `nightlife`, `food`,
`culture`, `green`, `waterfront`, `quiet`, `flat`, `no-highways`, or
`fewer-turns`)—or custom `.char` `character` channel weights—powering
interactive "Theme vs. Time" sliders without exact NP-hard RCSP overhead.

```json
{
  "waypoints": [[-90.2595, 38.6076], [-90.2470, 38.6052]],
  "mode": "bike",
  "optimize": "comfort",
  "maxExtraDuration": 600,
  "maxOptions": 5
}
```

| Field | Means |
|---|---|
| `waypoints` | Required. 2 to 30 waypoints (coordinates, pass-by objects, stop headings, or `ref` stops). |
| `mode` | Optional. `bike` (default), `walk`, or `car`. Car requests enforce the driving gate and shared car work budget (`car::REQUEST_WORK`). |
| `optimize` | Objective to optimize (required unless `character` is sent; mutually exclusive with `character`): `comfort`, `scenic`, `vibrant`, `indie`, `nightlife`, `food`, `culture`, `green`, `waterfront`, `quiet`, or `flat` for `bike` and `walk`; `no-highways`, `fewer-turns`, or `flat` for `car`. Cross-mode combinations answer `400 bad_request`. |
| `character` | Optional custom `.char` channel weights (`0.2..=5.0`) for bike and walk when `optimize` is omitted (answer reports `optimize: "custom"`). Mutually exclusive with `optimize`; refused on `car`, `scofflaw`, built-in channel names, unknown channels, or graphs without `.char`. |
| `relativeTo` | Optional baseline profile for the mode. Defaults to `direct` (`bike`, `walk`) or `fastest` (`car`). |
| `maxExtraDuration` | Optional upper bound on extra seconds above the baseline route (`0..=7200`). When neither `maxExtraDuration` nor `maxDuration` is given, defaults to +50% of baseline duration clamped to `60..=600` s. |
| `maxDuration` | Optional absolute duration ceiling in seconds (`1..=86400`), alone or alongside `maxExtraDuration`. Answers `422 no_route` if no route fits. |
| `maxOptions` | Optional integer in `2..=6` (default `5`): maximum number of non-dominated options returned. |
| `modifiers`, `sides`, `avoid` | Optional mode modifiers, walking sides, and avoid heads-ups (point, polygon, and `hard: true` exclusions), applied consistently across baseline and every sweep rung. |
| `at` | Optional local wall-clock departure time (`YYYY-MM-DDTHH:MM` or `YYYY-MM-DDTHH:MM:SS`, no UTC `Z` or timezone offset; bike and walk only). Modulates urban `.char` channels via `tod_periods` across baseline, sweep rungs, and Pareto objective evaluation (leaving `waterfront` unattenuated). |
| `geometry`, `steps`, `classes`, `infra`, `crossings`, `summary`, `explain`, `rampCrossings`, `parkNames`, `cues` | Optional formatting toggles applied to `baseline` and every entry in `options`, with the same defaults and validation as `/v1/route`. |

Unknown fields and explicit `null` values on typed fields answer `400 bad_request`.

**How it works:** the engine first routes the `relativeTo` baseline (hitting
prebuilt turn-table CCH sidecars when loaded) to establish baseline duration
and a fixed per-trip objective scale, then evaluates a curated ladder of 6
parameterized profiles interpolating from baseline (`alpha = 0`) to strong
objective preference (`alpha = 1`), followed by up to 2 adaptive binary-search
refinement steps near the duration ceiling (or largest frontier gap). Every
candidate is measured on its unpacked route for physical duration and exact
physical objective metrics, filtered strictly to the duration ceiling,
deduplicated by edge sequence, and pruned for strict Pareto dominance.

**The answer** returns `{baseline, options, optimize, relativeTo, attribution, meta}` (plus top-level `refs` when `waypoints` includes `ref` stops):

- `baseline`: shaped route for `relativeTo` (top-level `attribution` and `meta` are hoisted, as on `/v1/compare`).
- `options[]`: strictly ordered, non-dominated trade-off curve (from fastest to highest objective, at most `maxOptions` entries; may contain fewer entries—including 1—when fewer non-dominated routes exist within budget). Every consecutive pair satisfies `options[i].summary.duration < options[i+1].summary.duration` and `options[i].objectiveScore < options[i+1].objectiveScore`. Each entry carries:
  - all standard route fields (`distance`, `duration`, `ascent`, `descent`, `geometry`, `steps`, `classes`, `infra`, `crossings`, `summary`, optional `explanation`, `avoid`, `passes`, `profile`, `refs`),
  - `extraDuration`: seconds above `baseline.summary.duration`,
  - `objectiveScore`: normalized `0..=100` score (strictly higher is better),
  - `metrics`: objective-specific measured facts (`unprotectedBusyMeters`, `unsignalizedBusyCrossings`, `scenicShare`, `parkMeters`, `vibrantMeters`, `ascentMeters`, `motorwayMeters`, `trunkMeters`, `turns`, etc.),
  - `comparison`: structured `RouteComparison` against `baseline`, with divergence split/rejoin vertices pinned on both `baseline` and each option prior to RDP simplification.
- `attribution` and `meta`: combined credits, maps, elapsed `ms`, and total `work` across baseline and all sweep/refinement searches.


## POST /v1/sketch

Fits a hand-drawn line to streets and paths, from near its start to near its
finish. Send the finger's points in order; they do not need even spacing.
Intermediate points are hints, not stops the rider has to touch.
Small wobbles within 50 m add no offset cost; the requested profile's usual
street, turn and crossing preferences choose among nearby options.

```json
{
  "line": [[-90.259, 38.6076], [-90.258, 38.6077], [-90.254, 38.6077], [-90.25, 38.6076]],
  "mode": "bike", "profile": "safer"
}
```

| Field | Means |
|---|---|
| `line` | 2–2000 points in `[lng, lat]` order. Extra coordinates are ignored, as for a route. Consecutive duplicates are fine. The sum of the straight distances between consecutive points must be at least 1 m and at most **150 km**, including any wobbles or bends. This caps the whole drawn line, not just the distance between its ends. |
| `mode`, `profile`, `preferences`, `modifiers` | The street choice, by bike or on foot; Scofflaw isn't offered. A soft preference within the drawing's corridor: Safer favours quiet streets, Direct shorter connections. Access, one-way, barrier and turn restrictions still apply. |
| `sides`, `avoid` | As for `/v1/route`. |
| `cues` | Optional, as for `/v1/route` (1.6.0; [Cues](#cues-which-opening-and-whats-at-the-corner)). |
| `summary` | Optional boolean, default `true`. Includes standardized `summary` as on `/v1/route`; send `false` to omit it. |

The answer is **one `/v1/route` path**, with the same geometry, instructions,
classes, infrastructure, crossings, walking areas when loaded, and `meta`.
It adds this object (metres, rounded to one decimal):

```json
"sketch": {"meanOffset": 23.0, "maxOffset": 36.1}
```

`meanOffset` is the distance-weighted mean distance from the travelled route
to the original drawn polyline. `maxOffset` is the largest sampled distance.
Both use the unsimplified route, all geometry vertices and subdivisions no
more than 20 m apart, before the normal 1 m answer simplification. Sampling
can miss a maximum between samples by up to about 10 m. Dense finger points
do not receive extra weight. These are distances **from the route to the
drawing**, not confidence scores or differences from an unknown intended route.

Start and finish use the normal nearest-street snap (500 m, with the same
snap exclusions). A stroke with at least three points, more than 100 m of
drawn length, and ends **within 50 m** is treated as a loop: both ends of
the returned line are exactly the **start's snapped point**. A 60 m gap
stays open. Shorter strokes retain ordinary endpoint snapping, so a short
open line is not mistaken for a loop. Partial endpoint streets are not extended.

The route follows the drawing loosely, as a finger draws it. Within 50 m of
the line the profile chooses streets freely; the route usually stays within
150 m (about 70 m on average in hand-drawn tests), and goes up to about 220 m
where the profile's streets are a block or two away. It never strays more than
300 m. A line across a rail yard, river or motorway with no crossing within
300 m of it answers `no_route`. An ordered correspondence within 300 m
is required throughout, so neither line can skip a large bend or reverse
its progress to chase a brushed point. It may wait while the other line
rounds a corner. No physical street portion may be ridden twice, including
the loop's start/finish street: its two disjoint partial halves are allowed.
A figure eight may cross a junction twice. A drawing that deliberately
retraces the same street may be refused or fit a loop on separate nearby
streets. Very short/noisy strokes whose snapped path
collapses to less than half the drawn length are refused too.

Like `/v1/loop`, a sketch uses one regional map, chosen by the start's region
when possible. That map must cover all supplied points. The endpoint does
not stitch regional maps at artificial finger points.

Authentication, the 1 MB body limit, worker queue, JSON/method errors, rider
validation, response metadata and cancellation follow `/v1/route`. The
searches together may settle at most eight million directions. Errors use
existing codes; there is no new status or code:

| Status | Code | When |
|---|---|---|
| 400 | `bad_request` | Fewer than 2 or more than 2000 points, an invalid coordinate, less than 1 m of drawn line, or an invalid street choice. |
| 400 | `too_far` | More than 150 km of drawn line. |
| 422 | `off_map` | No one loaded regional map covers all supplied points. |
| 422 | `not_near` | Either endpoint has no eligible snap within 500 m. |
| 422 | `no_route` | The bounded search found no fit meeting the offset, order and no-reuse rules. Message: “Couldn't fit that drawing to streets. Try drawing closer to a street or path.” This can include endpoints that snap 300–500 m away. It does not prove the whole network is disconnected. |
| 422 | `search_exhausted` | The shared work budget ran out. |

**How it fits.** For an open stroke, one A\* search between the two
endpoint snaps, priced at the profile's own cost plus `0.05 + (max(0, offset -
50) / 200)^2` a metre, where offset is the distance from the drawn line,
sampled every 20 m along streets. The 50 m dead band lets a finger wobble
without rewarding another turn, and the small extra lets the profile's own
turn and crossing costs choose. Every addition is nonnegative, so the
model's search bounds still hold, and times still come from its ordinary
speeds. Streets more than 300 m from the drawing are closed to the search.


## POST /v1/annotate

The bike infrastructure and busy crossings along a line already drawn on
streets, told as a route answer tells them: for saved routes, GPX imports
and older routes, which don't carry Sidewinder's `crossings`. Send
the line as it is. A route answer's own `geometry.coordinates`, sent back, get exactly
that answer's `infra` and `crossings` on the same map.

```json
{
  "line": [[-90.25549, 38.60751, 151], [-90.25512, 38.60749, 151], ...],
  "mode": "bike", "profile": "safer"
}
```

| Field | Means |
|---|---|
| `line` | 2 to 10,000 points, `[lng, lat]`, in order. Anything after the first two numbers is ignored, so a route answer's `geometry.coordinates` (with elevation) can be sent unchanged. Repeated points are fine. The sum of the straight distances between consecutive points must be at least 1 m and at most **300 km**. |
| `rampCrossings` | As for `/v1/route`: optional, default `false`. The same additional fields and crossing sources, with indices on the input line. |
| `summary` | Optional boolean, default `true`. Includes a standardized `summary` over the matched runs; send `false` to omit it. |
| `audit` | Optional, default `false`. Send `true` or `{"maxHotspots": 10}` (`1` to `20`) to emit ranked hazard and stress stretches in `hotspots[]`. |
| `repair` | Optional, default `false`. Send `true` or an object to search for calm local bypasses around the top repairable hotspots and emit `repairs[]`, `repairSummary`, and `repairedGeometry`: `maxFixes` (`1` to `5`, default `3`), `maxExtraDuration` (`0` to `1800` s total, default `420`), `maxFixExtraDuration` (`0` to `600` s per fix, default `180`), `profile` (defaults to `safer` for bike and `chill` for walk; accepts `safer`, `direct`, `explore`, `blank` for bike or `chill`, `direct`, `explore`, `blank` for walk; refuses `scofflaw`; inherits caller modifiers and preferences), `geometry` (`"geojson"` default, `"polyline"`, or `"polyline6"`), and `steps` (`false` default). |
| `avoid` | Optional array of heads-ups (same format as `/v1/route`, up to 64 entries) applied when searching for repair bypasses (hard exclusions and soft penalties are preserved alongside hotspot penalties). |
| `mode`, `profile`, `preferences`, `modifiers` | As for `/v1/route`. They say which ways the line can be on (a bike line isn't matched onto a motorway, nor a step-free walk onto steps) and which of two ways side by side the model would take where the line can't tell. Send the route's own mode and profile; for a GPX track, its mode and the default profile. |

```json
{
  "matched": 0.982,
  "infra": [[12, 40, "paint", "South Grand Boulevard"], [52, 61, "path", ""]],
  "crossings": [{"index": 57, "coord": [-90.24327, 38.60358], "street": "Arsenal Street", "light": true, "kind": "cross", "class": "tertiary", "lanes": null, "maxspeed": null}],
  "unmatched": [[88, 97]],
  "meta": {"engine": "sidewinder", "version": "3.3.0", "ms": 4.1, "work": 3120, "maps": [{"region": "north-america", "builtAt": "...", "osmAsOf": "..."}]}
}
```

| Field | Means |
|---|---|
| `matched` | The share of the line's length matched to streets, 0 to 1, rounded down to three decimals: exactly 1 when `unmatched` is empty, and never 1 when it isn't. |
| `infra` | `[from, to, kind, name]` where the matched line is on bike infrastructure, as in `/v1/route`. `from` and `to` count the points sent. Where the line has few points, a short span can start and end at the same one. |
| `crossings` | `{index, coord, street, light, kind, stop, class, lanes, maxspeed}` as in `/v1/route`: busy streets crossed (`cross`), turns across busy traffic (`left`, or `right` where traffic drives on the left), lights and stops by the same rules. `coord` is where the matched streets cross, which can be a few metres from the points sent. `index` counts the points sent. For a turn (`left`, `right`) it's the point at the junction. For a `cross`, route answers give the nearer end of the segment of their simplified line the crossing is on; annotate gives the same where no point was sent between that segment's two ends (so a route's own line gets the route's index), and otherwise the point sent nearest the crossing along the line, so a dense GPS track's index is beside it. |
| `unmatched` | `[from, to]` spans of the points sent with no confident match: stretches more than 25 m from any street or path the profile can use, or whose nearby streets don't join up along the line. A span runs from the matched point before it to the matched point after it. Spans come in order and never overlap; two can share an end point, where a matched stretch lies between two points sent. Nothing is told about the unmatched stretches. On a sparse line, though, a short matched stretch between two far-apart points can give `infra` or a crossing at a span's end point. Empty when the whole line matched. |
| `summary` | Omitted when `summary: false`. Standardized measured `summary` over all matched runs, matching `crossings` counts. |
| `hotspots` | Omitted unless `audit` is enabled. Ranked array of `{id, rank, kind, severity, score, street, inputSpan, coord, bbox, distance, duration}` with optional measured facts (`lanes`, `maxspeed`, `surface`, `gradePct`, `ascent`). `kind` is `"unprotected_busy"`, `"unsignalized_crossing"`, `"steps"`, `"rough_surface"`, or `"steep_climb"`. Unmapped surfaces and missing elevations are never flagged. |
| `repairs` | Omitted unless `repair` is enabled. Accepted local bypass suggestions (empty when no better bypass exists inside the duration budgets): `{hotspotId, hotspotKind, street, replaceSpan, originalSummary, bypassSummary, delta, geometry}` plus optional `steps` when `repair.steps` is `true`. `replaceSpan` is `[fromIdx, toIdx]` in the input line; `delta` holds `{duration, distance, busyMeters, unprotectedBusyMeters, unsignalizedBusyCrossings, ascent}` (`bypass - original`). Each accepted fix is non-overlapping, cuts the targeted hazard measurably, and does not introduce worse hazards. |
| `repairSummary` | Omitted unless `repair` is enabled. `{fixCount, totalExtraDuration, totalExtraDistance, busyMetersAvoided, unprotectedBusyMetersAvoided, unsignalizedCrossingsAvoided, summary}`, where `summary` is the full repaired track's standardized `RouteSummary`. |
| `repairedGeometry` | Omitted unless `repair` is enabled. Full stitched track geometry (in `repair.geometry` format) with accepted bypasses spliced cleanly into the preserved remainder of the line (including any unmatched input stretches). |
| `meta` | As every answer's: the one map used, and `work`, the matcher's plus any repair searches'. |

**How a line is matched.** Each point, and every 10 m between points, is
matched to a street or path within 25 m that the profile can use, in order.
Consecutive matches must join along the streets by a way at most half again
as long as the line between them, plus 25 m: no shortcut across a block, no
detour round one. A match can go against a one-way, at a price, as riders do
and maps change. Up to 60 m of line with nothing near, or whose nearby
streets don't join up, is bridged when the streets either side do join up
consistently; anything longer is unmatched, and matching starts again after
it. A matched stretch under 20 m, not the whole line, isn't trusted. A line
turning back in the middle of a street turns there; one turning near a
junction (within 3 m) turns at it.

How closely to follow the line comes from the line itself: the distances
from its points to the streets give its spread. A line that lies on its
streets, such as a route answer or another engine's route, is followed as it
is, turns and short there-and-back spurs included; the profile only chooses
between ways about a metre apart (a cycle track drawn beside its road). A GPS
track wanders a few metres either way, so it can't tell the cycle track from
the road or the sidewalk: there, turns count against a match (so it doesn't
hop from one to the other), and each matched stretch is then replaced by the
profile's own route along the line, as long as that keeps within 25 m of the
line, in order, and isn't more than a quarter longer. The same goes for a
sparse line that cuts corners between its points.

**The same code as routes.** Each matched stretch is put together as a route
and told by the same code as route answers (stretches, simplification,
crossing grids, signals, stops), then its indices are moved onto the points
sent. Sending a route answer's `geometry.coordinates` back gives `matched` 1, no
`unmatched`, and the same `crossings` and `infra`, with two exceptions:

- A route that starts or ends exactly at a junction can begin or end with a
  stretch it rides for 0 m. Its `infra` span of no length (`from` and `to`
  the same point) and any turn crossing at that junction aren't reported.
- A route with stops is matched as one line: an `infra` span runs on through
  a stop (a route answer splits it there) unless the route turns back in the
  middle of the street at it, and a turn at a stop is checked like any other
  turn. Crossings near a stop can differ too: the route answer's line has a
  point at the stop that annotate's needn't, so a crossing there can move a
  point or two, or, rarely, be found by one and not the other (in a review
  of 190 three-stop routes, 12 moved and 3 were found by only one).

A route planned on an older map can have stretches that changed: those come
back unmatched.

**Send the line's own points.** Crossings are found on the streets matched,
so they're only as good as the match. A route answer's `geometry.coordinates`, or a GPS
track's own points, are fine as they are, however far apart their points
are on a straight street. A line resampled or thinned to points far apart
cuts its corners, and `matched` doesn't show it: a cut corner is still
within 25 m of a street. Resampled from planned routes in Missouri and Paris,
the share of crossings found that the route had (their precision) is 0.99–1
with a point every 10 m, 0.91–0.98 every 25 m, 0.81–0.99 every 50 m,
0.69–0.88 every 100 m, 0.58–0.80 every 200 m and 0.46–0.70 every 400 m,
while `matched` stays at 0.97 or more up to 200 m and 0.92 at 400 m.
Don't simplify or thin a line before sending it; if it
has to be resampled, keep its points within 10 m of each other.

**Limits and errors.** One map answers: the one with most of the points, the
one whose own area holds the first point among equals. Points it doesn't
cover go unmatched. Keys, the 1 MB body limit, the worker queue, JSON and
method errors, street-choice validation and cancellation follow `/v1/route`; the
matching shares the eight-million work limit.

| Status | Code | When |
|---|---|---|
| 400 | `bad_request` | Fewer than 2 or more than 10,000 points, a point not on Earth (not two finite numbers in range), less than 1 m or more than 300 km of line, or an invalid street choice. |
| 422 | `off_map` | No loaded map covers any of the points. |
| 422 | `search_exhausted` | Matching reached the work limit. A 137 km line settles about 35,000. |

A 5 km line of 300 points takes about 4–9 ms on a warm city map, through
the handler; a 137 km GPX line of 10,000 points 57–74 ms. Cache annotations like routes, by version and the
map's `builtAt`.


## POST /v1/loop

A ride or walk that comes back to its start (a "loop from here").
Give either a distance or a riding/walking duration, and change `seed` for “Try
another”. Explore (`explore`) is the default.

```json
{
  "from": [-90.2555, 38.6075],
  "mode": "bike",
  "profile": "explore",
  "distance": 15000,
  "seed": 0,
  "preferences": {"hills": 0.2}
}
```

| Field | Means |
|---|---|
| `from` | `[lng, lat]`, snapped like `/v1/route`, within 500 m of a usable street or path. |
| `mode`, `profile`, `preferences`, `modifiers` | The street choice, by bike or on foot; `explore` by default. Scofflaw isn't offered for loops. |
| `distance` | Target metres: 1,000–100,000 by bike, 500–30,000 on foot, inclusive. Give this or `duration`, not both. |
| `duration` | Target seconds at the route's own speeds, excluding stops: 300–21,600 by bike, 360–21,600 on foot. |
| `seed` | Signed 64-bit integer, default 0. The same request and map give the same route; increment for another choice. A constrained street network may give similar choices. |
| `sides`, `avoid` | As for `/v1/route`. |
| `character` | Optional custom `.char` channel multipliers (`0.2..=5.0`), as for `/v1/route`. |
| `at` | Optional local wall-clock departure time (`YYYY-MM-DDTHH:MM` or `YYYY-MM-DDTHH:MM:SS`, no UTC `Z` or timezone offset). Modulates urban `.char` channels via `tod_periods`, shifts corridor-anchored loop ranking toward corridors active at that hour, and filters `characterPlaces` when `passPlaces.openAt` is absent. |
| `characterPlaces` | Optional boolean, default `false`. When `true` with `summary: true`, populates `summary.character.highlights[].places` from the mounted place source (honoring `passPlaces.openAt` or `at`). |
| `passPlaces` | Optional: pass a few places worth seeing, inside the loop's length (since 1.3.0; [Places on a loop](#places-on-a-loop), below). |
| `cues` | Optional, as for `/v1/route` (1.6.0; [Cues](#cues-which-opening-and-whats-at-the-corner)). |
| `summary` | Optional boolean, default `true`. Includes standardized `summary` as on `/v1/route`; send `false` to omit it. |

**Corridor-anchored loops:** when `passPlaces` is omitted, a `.char` sidecar is loaded, and the requested profile boosts at least one street-character channel (`explore` by default, or any built-in/custom character multiplier `> 1.0`), Sidewinder discovers distinct reachable high-character corridors within `12%–45%` of the loop's target distance, ranks them by intensity, length, optional `at` activity, and distance fit, and anchors the far leg of the loop onto the `(seed mod k)`-th distinct corridor. Incrementing `seed` cycles through distinct corridors before falling back to swayed variations and standard geometric headings. Every corridor-anchored loop enforces the same `<= 15%` target tolerance, `<= 15%` reuse limit, spur removal, and turn legality, falling back cleanly to a plain geometric loop whenever no corridor fits.

The answer is exactly one `/v1/route` path, with `geometry.coordinates` starting and ending
at the same snapped point, ordinary instructions, and one extra field:

```json
{"loop": {"target": {"distance": 15000.0}, "seed": 0}}
```

For a duration request, `target` is `{"duration": 3600.0}` instead. The other route
fields, including `meta`, `areas` when available, and their units are
unchanged. Internal waypoints are not stops and do not produce waypoint
instructions. `meta.work` includes every candidate search, including
discarded candidates. `meta.ms` is diagnostic and will vary between calls.

A successful loop is within 15% of the requested distance or time, measured
before whole-metre/second response rounding. At most 15% of its travelled
length is on portions of streets used more than once, counting both uses
and either direction. The two disjoint halves of the starting street do not
count as reuse. These limits may leave no answer near a dead end, a small
island, a map edge, or a place with few ways around. Loops stay on the map
selected for the start; they do not stitch regions together.

Auth, JSON, body-size, queue and street-choice validation are shared with `/v1/route`.
Errors use the existing codes:

| Status | Code | When |
|---|---|---|
| 400 | `bad_request` | Missing or invalid start; neither target, both targets, nonpositive or too-small target; an invalid street choice or seed type. |
| 400 | `too_far` | Distance above the profile's cap, or duration above six hours. |
| 422 | `off_map` | The start is outside coverage. |
| 422 | `not_near` | No usable street or path within 500 m of the start. |
| 422 | `no_route` | No candidate met both the target and reuse limits. Message: “Couldn't find a loop that length here. Try another length or start.” |
| 422 | `search_exhausted` | The bounded searches ran out of work without an acceptable loop. A suitable loop might still exist. |

Search work is deterministic, not bounded by a wall-clock race: at most 12
three-leg candidates, four acceptable candidates compared, and a shared cap
of 0.5–8 million settled directions scaled to the target. Request cancellation
stops candidate searches just as it stops route searches. No new error code,
graph format, map rebuild or engine version change is needed for this addition.

**How it chooses.** The seed sets a heading. Two anchors, about 60 degrees
apart and each about a quarter of the estimated trip length from the start,
make a triangle with it, and the ordinary search routes its three legs under
the requested model. Later legs pay eight times for streets already used, in
either direction. After each candidate the anchors' distance is scaled by
requested over actual length or time, and a direction that fails is rotated.
The anchors are then taken out of the line, a spur that turns back at one is
cut, and the whole line is checked against turn restrictions, including
those across an anchor. Among acceptable candidates, Explore weighs its share
of busy roads first; length error, reuse and the model's cost per metre break
close choices.


### Places on a loop

With `passPlaces`, a loop passes a few places worth seeing, chosen by the engine from its place source (`serve --place-list` or a custom `PlaceSource`), and says which. It's the same option as a route's, with the same filter, and the same section in the answer:

```json
{"from": [-90.2555, 38.6075], "mode": "bike", "distance": 15000, "seed": 2,
 "passPlaces": {"filter": {"tags": ["sight", "offbeat", "nature_and_parks"]}}}
```

The engine plans the loop as asked first, without places: the **plain loop**, exactly the answer the request would have without `passPlaces`. Then it takes the places within the loop's reach of its start that pass the filter (as a route's: `filter`, `exclude`, `only`). Places within `within` of the start (for an outline, within `within` of its edge, not merely inside it) are not planned past and don't count toward `max` or the plain loop's worth, though they are still named as passed when the answered loop passes within `within` of them. For each of 24 headings round the start, the places near the triangle a loop on that heading starts from (within a quarter of its side, at least 150 m and at most 1.5 km) form that heading's pool, valued at worth less half a point for each minute of the way out to the place and back. The seed order picks one set per heading (at most `max` places, at least 180 m apart), and the loop is planned again on the seed's heading with its places as pass-by points on its legs: the same target (within 15%), reuse limit, spur cutting and turn rules as any loop. **The places fit inside the loop's length**; they never add to it.

Each loop the search makes within the target is checked as the rider would see it, against the plain loop: with `busyGuard` (by bike), no more riding on busy streets than the plain loop's plus 25 m, 1% of its length, and the union of the passed places' unavoidable busy approaches (1.7.0: found by one multi-source search into and one out of each place's passing stretches to the wider non-busy street network 400 m away or the start, charged to the request's work and giving 0 m if the budget runs out, with each busy stretch counted once across the set, capped at 300 m per passed place and 600 m for the loop — 0 m for any place reachable on quiet streets, so a loop can visit a place on or ringed by busy streets without taking a long busy road on that excuse), and no more unsignalized busy crossings; on every trip, no more spurs; and the places it names worth more (the highest of `sightseeing`, `offbeat` and `quality`) than those the plain loop passes anyway. A loop that fails sways a little round the start and tries again; the first that passes is the answer. When none does (every place of the set dropped, including sets whose places are all unreachable), the engine tries one more set (two in all) that shares no place with the ones already dropped — starting half the seed order on and wrapping round, or rebuilding from the remaining places if every heading's initial set shared a dropped place — and then answers the plain loop.

- **The seed** picks the set: seed 0 the best; each seed after it takes a fresh set (varying which places and which subset when a small pool or cluster has more than `max` places or places closer than 180 m), sharing the fewest previously shown places, then the heading farthest round from those before it. So "try another" gives other places or subsets first, and another direction when sets repeat. Where there are fewer sets than seeds, they come round again. The same request, map and places give the same answer.
- **Fields:** a route's `passPlaces` fields, but not `maxExtraDuration`, `maxExtraShare` or `corridor` (400): a loop's budget is its length, and its places are found round its start, not along a line. `within` (40 m), `max` (3) and `busyGuard` (by bike, not on foot) are as for a route.
- **By bike and on foot** alike; only `busyGuard`'s default differs.
- No places nearby, none that qualify or none a loop of that length can pass are not errors: the answer is the plain loop, with an empty `places`.

**The answer** is the loop past the places (or the plain loop), with `loop` as always, `meta.places`, the places' credits in `attribution`, and the `passPlaces` section of a route's, but for two fields:

```json
"passPlaces": {
  "places": [
    {"id": "p0c43qa6wze8c", "name": "Compton Hill Water Tower", "sightseeing": 8.5, "quality": 9.1, ...,
     "planned": true, "at": 2330, "off": 36, "side": "right", "index": 31},
    {"id": "pbv6jqczm5y9z", "name": "Anheuser-Busch Brewery", "sightseeing": 6.2, "quality": 9.7, ...,
     "planned": true, "at": 8116, "off": 36, "side": "left", "index": 74},
    {"id": "p5xj8zv8kr5mk", "name": "Lemp Mansion", "sightseeing": 7.0, "quality": 8.5, ...,
     "planned": true, "at": 9238, "off": 20, "side": "left", "index": 78}
  ],
  "dropped": [],
  "extraDuration": 0,
  "plain": {"distance": 16552, "duration": 4088},
  "unknown": []
}
```

That's a 15 km Explore loop from Tower Grove Park in St. Louis (Missouri's map, with places from North America's index of 2026-11-16 in a places file): 14.3 km past the three places, where the plain loop for seed 2 was 16.6 km past none.

| Field | Means, on a loop |
|---|---|
| `places` | As a route's, in the order the loop passes them: `planned` is `true` for a place the loop was planned past, `false` for one it passes anyway. A place has no `extraDuration`: a loop doesn't price places one by one. |
| `dropped` | As a route's: `too_costly` means no loop of the length asked passed it (the length is the budget); `unreachable`, `busy_streets`, `unlit_crossings`, `spur` and `work` as for a route. |
| `extraDuration` | Seconds the answered loop takes over the plain loop's, never below 0. Both keep to the target, so it's small, and 0 when the answer is the plain loop. |
| `plain` | The plain loop's `{distance, duration}`. |
| `budget` | Not answered: a loop's budget is its target. |
| `unknown`, `error` | As a route's. |

**Work.** Each set tried has an allowance of its own beside the plain loop's, the same size (0.5 to 8 million settled directions, scaled to the target); `meta.work` counts every search. A loop with `passPlaces` takes two to three times as long as one without.

**Caching** as for a route's `passPlaces`: key by `meta.places[].builtAt` too.

**Refusals**, beside the loop's own and a route's `passPlaces` checks:

| Status | Code | Message | When |
|---|---|---|---|
| 400 | `bad_request` | passPlaces.maxExtraDuration is for routes: a loop's places fit inside its length. | Also for `maxExtraShare` and `corridor` |


## POST /v1/detours

This says how much each stop on a list adds to a trip. It runs two searches however many stops there are (up to 200). It's for "coffee on the way": the client picks the candidates, and Sidewinder says what each one costs in distance and minutes.

```json
{
  "from": [-90.3245, 38.6128], "to": [-90.2555, 38.6075],
  "stops": [[-90.3103, 38.61064], [-90.2800, 38.6200], [-90.2650, 38.6110]],
  "mode": "bike", "profile": "safer",
  "maxExtraDuration": 360
}
```

```json
{
  "distance": 6982, "duration": 1519,
  "stops": [{"extraDistance": 0, "extraDuration": 0}, null, {"extraDistance": 376, "extraDuration": 64}],
  "meta": {"engine": "sidewinder", "version": "3.3.0", "ms": 80, "work": 488300, "maps": [{"region": "north-america", "builtAt": "...", "osmAsOf": "2026-10-12T20:21:35Z"}]}
}
```

- `distance` and `duration` are for the trip without stops. `stops` come back in the order they were sent.
- A stop's extra covers riding to where it meets the street, then on to the finish, against the trip without it. It uses the same street choice, and is never below 0.
- A stop is `null` when it's off the map or more than 200 m from a street, or when it adds more than `maxExtraDuration` seconds. The default is 360 (six minutes); more than 1800 counts as 1800.
- The street choice (Scofflaw and `mode: "car"` included), `sides`, `avoid` and the errors are as for `/v1/route`.
- **Car mode:** enforces the `driving` gate (`403 not_in_plan` / `400 bad_request`), returns `422 off_map` on graphs without car ways, enforces the 100 km straight-line leg cap (`400 too_far`) when the region has no car hierarchy, shares `admission.car` and the 16M car work budget, and matches `/v1/route` physical car turn delays and `from`/`to` private-access `car::Ends`. Because detours run two fixed searches from `from` and `to` rather than one search per stop, a stop snapped to an access-restricted (`private`/`destination`) street outside `from`/`to`'s areas returns `null`; car detour pruning also caps cost-per-second scaling at 5× (so stops reachable only along heavily penalized stretches such as toll roads under `avoidTolls` or ferries under `avoidFerries` may be omitted as `null`), and `fewer-turns` prices turns using the `from`→`to` leg distance.


## POST /v1/matrix

Travel times and distances across streets: either one-to-many (`from` and `to`) or a rectangular `N × M` matrix (`origins` and `destinations`, including `N × 1` reverse matrices such as many homes to one office).

**One-to-many (`from` / `to`):**

```json
{
  "from": [-90.2555, 38.6075],
  "to": [[-90.2440, 38.6150], [-90.2300, 38.6200]],
  "mode": "bike", "profile": "safer",
  "maxDuration": 1800
}
```

```json
{
  "results": [{"duration": 412, "distance": 1580}, null],
  "meta": {"engine": "sidewinder", "version": "3.3.0", "ms": 61.2, "work": 184233, "maps": [{"region": "north-america", "builtAt": "...", "osmAsOf": "2026-10-13T20:21:31Z"}]}
}
```

**Rectangular `N × M` (`origins` / `destinations`):**

```json
{
  "origins": [[-90.2555, 38.6075], [-90.2440, 38.6150]],
  "destinations": [[-90.2440, 38.6150], [-90.2300, 38.6200]],
  "mode": "bike", "profile": "safer",
  "maxDuration": 1800
}
```

```json
{
  "durations": [[412, null], [0, 380]],
  "distances": [[1580, null], [0, 1420]],
  "meta": {"engine": "sidewinder", "version": "3.3.0", "ms": 24.1, "work": 92140, "maps": [{"region": "north-america", "builtAt": "...", "osmAsOf": "2026-10-13T20:21:31Z"}]}
}
```

- Send either `from` and `to` (1D `results`) or `origins` and `destinations` (2D `durations` and `distances`, row-major `origins.len() × destinations.len()`). Mixing `from`/`to` with `origins`/`destinations`, sending explicit `null` for any of them, or omitting one half answers 400 `bad_request`.
- `to` is 1 to 200 `[lng, lat]`. For rectangular requests, `origins` is 1 to 200 `[lng, lat]`, `destinations` is 1 to 200 `[lng, lat]`, and `origins.len() × destinations.len()` is at most 2,500 pairs. A plan's `matrix_points` limit caps `to.len()` for single-origin requests and `max(origins.len(), destinations.len())` for rectangular requests (403 `plan_limit`; see Size limits, at the top).
- Answers agree with `/v1/route` for each `(origin, destination)` pair under the same street choice, respecting one-way streets, directional bike lanes, turn and crossing penalties, elevation grades, walking sides, `avoid`, and private streets ([Private streets](#private-streets)). The exceptions, by design: points 200–500 m from a street (`null` here, routed there), slices with more than 8 unique snapped points needing Safer's distance-cap check (below; rectangular matrices count unique snapped points per slice and evaluate each slice atomically within a 64-check total cap), and points a route moves off an island of the map, which are `null` here.
- A cell is `null` when its origin or destination is off every map (or no single loaded map covers both endpoints), more than 200 m from a street or path the traveller can use, unreachable, or more than `maxDuration` seconds away. In single-origin mode `from` must be on a map and within 500 m of a street (422 `off_map` or `not_near`); in rectangular mode pairs are grouped by the loaded map covering both endpoints (preferring the origin's owner, and driving-capable maps for `mode: "car"`), off-map or cross-region cells are `null`, and 422 `off_map` is returned only when no origin or destination is on any eligible map. Any unreadable coordinate (not `[lng, lat]` or outside -180..180 / -90..90) is refused with 400 `bad_request`.
- `maxDuration` is seconds, 1800 by default and at most 3600. A larger value counts as 3600.
- The street choice (Scofflaw and `mode: "car"` included) is as for `/v1/route`, as are keys and the other errors.
- Searches dispatch along the smaller axis so `N × 1` reverse matrices are as fast as `1 × N` forward matrices: Turn-Table RPHAST (`N × M` target selection + downward sweeps) and shared forward/backward climbs (`one_to_many` / `many_to_one`) run when `.tt` is available, with CCH-guided A* and forward/backward bounded `Tree` searches (`forward_time_reach` / `backward_time_reach`) as automatic fallbacks. Large matrices borrow only idle helper workers above the server's reserved worker headroom so primary `/v1/route` traffic is never starved.
- A point that even a straight line at the profile's top speed can't reach in time (150 km/h by car, a ferry's 30 km/h by bike, 15 km/h on foot) is null at once: the search doesn't look for it. A call whose points are all that far away costs no search at all.
- **Car mode:** enforces the `driving` gate, returns `422 off_map` on graphs without car ways, uses `admission.car` and the 16M car work budget, includes physical car turn delays and private-access `car::Ends` (routing targets in unrelated private areas per pair), routes `fewer-turns` per pair for exact parity with `/v1/route`, and preserves Turn-Table RPHAST acceleration for plain `fastest`.
- Since 2026-10-23 a call whose points are all final early can answer where it used to run out of work and answer 422 `search_exhausted`; the points it answers are the same as before. Points' times and distances never changed.
- Where Safer's distance cap could change a point's answer (its route there is more than twice the straight line, or the search didn't reach it but a straight line at 30 km/h could make it in time), and there are at most 8 such points, each gets `/v1/route`'s capped answer, one extra search each. With more (a chaser far behind), every point keeps the outward search's answer, so the call costs one search and its points answer by one rule. A point out of straight-line reach still counts towards the 8 when its route is more than twice the straight line; in the rare call where that could tip the count, the search goes on to find out. `/v1/detours` deliberately keeps its uncapped base. Design for one call per chaser every 30-60 s.
- Outward and backward searches have the same 8-million-direction work limit as a route search. An exhausted tree returns 422 `search_exhausted`, rather than an incomplete list of null points or stops. Dropping a request cancels its search and frees the worker when the loop next checks.
- A local release benchmark on Missouri, with a warm server and `maxDuration` 900/1800/3600, took about 83/141/160 ms by bike (`safer`) and 25/26/80 ms on foot (`chill`) for 200 points spread over St. Louis. For 50 points about 146 m apart on a 7.16 km bike route, with the origin 1.29 km off the line, it took 61/65/66 ms by bike and 12/28/67 ms on foot. One point 30–60 km from a city centre stops early and costs almost nothing.


## POST /v1/isochrone

Where a traveller can get from a point — or where they can reach that point from — within a few times: an area per band, as a GeoJSON MultiPolygon. "Where can I get in 10, 20 or 30 minutes from here" (`direction: "from"`, default) or "where can I reach this office from in 10, 20 or 30 minutes" (`direction: "to"`).

```json
{
  "from": [-87.6278, 41.8819],
  "direction": "from",
  "mode": "bike", "profile": "safer",
  "bands": [600, 1200, 1800]
}
```

```json
{
  "bands": [
    {"duration": 600, "area": {"type": "MultiPolygon", "coordinates": [[[[-87.63912, 41.87764], [-87.63843, 41.87764], ...]]]}},
    {"duration": 1200, "area": {"type": "MultiPolygon", "coordinates": [...]}},
    {"duration": 1800, "area": {"type": "MultiPolygon", "coordinates": [...]}}
  ],
  "complete": true,
  "meta": {"engine": "sidewinder", "version": "3.3.0", "ms": 744.3, "work": 1945919, "maps": [{"region": "north-america", "builtAt": "...", "osmAsOf": "..."}]}
}
```

- `bands` are 1 to 3 times in seconds, each more than 0 and at most 3600; 600, 1200 and 1800 when left out. Anything else answers 400 `bad_request`. The answer's bands are in the order sent.
- `direction` is optional: `"from"` (default, outward from `from`) or `"to"` (reverse isochrone: places from which a traveller can reach `from` within each band). Any other value answers 400 `bad_request`. When `direction` is `"to"`, the backward street search evaluates one-way streets, directional bike lanes, turn and crossing penalties, elevation grades, walking sides, and car private-end admission in the actual travel direction toward `from`, so a point `A` that routes to `from` in `t` seconds is inside every band `>= t` (and excluded when a one-way or uphill climb pushes `A → from` past the band even if `from → A` would fit).
- `from`, the street choice (Scofflaw and `mode: "car"` included), `sides` and `avoid` are as for `/v1/matrix`, and so are keys and errors: 422 `off_map` or `not_near` for the anchor point, 422 `search_exhausted`, 503 `busy`.
- **What's shaded:** the streets and paths the traveller can use, as far along each as the route Sidewinder would give them gets in time (the same search and times as `/v1/matrix`; a street reached partway counts up to where the time runs out), and the ground round them. Round a street the area reaches up to 100 m by bike (50 m on foot, 300 m by car), less near the band's edge: as far as there's time left to go at riding pace, 18 km/h (walking pace, 5 km/h; urban driving pace, 54 km/h), and never onto ground nearer a street nobody reaches in time. Blocks fill in; water, rail yards, parks without paths and anything else past that stay out, as holes. Holes under a hectare (a quarter on foot, 5 hectares by car) are filled. A ferry's water isn't shaded; the streets past it are, when the crossing fits in time.
- **Car mode:** enforces the `driving` gate, returns `422 off_map` on graphs without car ways, shares `admission.car` (acquired before the isochrone slot so queued car isochrones never block bike or walk isochrones) and the 16M car work budget, enforces `car::Ends`, and scales `fewer-turns` turn penalties once from the longest band's driving horizon (`longest × 15 m/s`, up to the 300 s turn cap). Because `fewer-turns` uses one horizon turn price across the whole band instead of each destination's individual straight-line leg distance, a short-leg point near the band edge can occasionally sit just outside a `fewer-turns` isochrone even though `/v1/route` reaches it in time with a lower short-leg turn price.
- **Nothing reachable is left out:** a street point `/v1/route` or `/v1/matrix` answers within a band's time is inside that band's area. Two things take care:
  - Finding every place's own route would mean searching a whole city (Safer prices a long busy road far above its quiet streets), so the search stops once little of what could be in time is left unsettled, or once settling more stops helping, and at 1 million directions settled wherever it stands. What it leaves unsettled gets the earliest time any route could get there: shaded generously, never less.
  - Safer's distance cap: where Safer's own route to a place runs more than twice the straight line and twice Direct's route there, `/v1/route` (and the matrix, for a few points) gives it a more direct route instead. Those places, and places the search didn't settle under Safer, take the fastest time any route could get there when that's earlier. So does a place 25 km or more away in a straight line (only a ferry gets that far in an hour), where `/v1/route`'s search is weighted.
- `complete` is `false` when the search stopped at its work limit, or where settling more stopped helping, with more than 3% of what could be in time unsettled and some of the area drawn from the earliest time: expect more generous shading. `true` otherwise. Added 2026-10-23; two answers in three were complete in the tests.
- **What's shaded too much:** the edge runs a little past where time runs out along each street (a cell of the grid and the simplification), and the bounds above shade some places whose own route is later. Over random street points, for every profile, 5.7% of those inside a band were late (by a median of 7 s, nine in ten within 18 s). Safer by bike shades more where its cap applies, mostly near rivers with a busy bridge: the fastest time stands in for the more direct route `/v1/route` would give, which can be slower.
- **Walking sides:** a street's points take the earlier of its two sides' times, so the far side of a street can be shaded a crossing early. The checks above include walks with sides; none put a point outside its band.
- **Shape:** each band's area holds the shorter bands' (they're simplified together). Rings are closed, outer rings anticlockwise and holes clockwise (RFC 7946), and no ring crosses another. Coordinates are on a lattice of 1e-5 degrees (about a metre), and outlines are checked for crossing, or coming within 3 steps of each other, on that lattice, so rounding can't break the nesting. The start (snapped to its street) is in every band, so even a band of a few seconds is a small area round it. An area that crosses the antimeridian comes in two pieces, cut at 180 degrees, each in ordinary longitudes; one at a pole stops at 90 degrees.
- **Size:** outlines are simplified to within 20 m by bike (10 m on foot, 60 m by car), on a 25 m grid (10 m on foot, 120 m by car). A band of more than 2,000 points is drawn again on bigger cells, so a band is at most about 2,000 points (roughly 45 KB). Three bands of 30 minutes by bike come to 28-57 KB in dense cities, on foot 19-28 KB.
- **Cost:** the search settles at most 1 million directions, and Safer by bike up to about a million more for its cap (the fastest times and Direct's routes). Three bands of 30 minutes by bike typically take 0.3–0.8 s locally, on foot 0.05–0.3 s. At most a third of the server's search workers run isochrones concurrently; more wait, then answer 503 `busy` (5 s after upload, parsing, slot and search together). Dropping the request cancels the search and polygon extraction.
- **Calling and caching:** ask when the overlay is turned on, and again when the rider has moved well away from the last answer's point (a few hundred metres). Round `from` to about 100 m first (three decimals of latitude, and of longitude at mid-latitudes), and key the cache on the rounded point, `direction`, `mode`, `profile`, `preferences`, `modifiers`, `sides`, `avoid`, `bands`, the answer's `meta.version` and the region's `builtAt` (the answer's `meta.maps[].builtAt`, or `/v1/health`). The answer is the same for the same request on the same build. Draw the longest band first and the shortest on top.


## POST /v1/corridors

Discovers and ranks reachable street-character corridors within a travel-time budget from a starting point ("what lively food, indie, nightlife, culture, or waterfront streets can I reach within 20 minutes by bike or on foot?").

```json
{
  "from": [-90.2555, 38.6075],
  "mode": "bike",
  "maxDuration": 1200,
  "themes": ["food", "indie"],
  "at": "2026-06-15T19:30",
  "limit": 8,
  "includePlaces": false
}
```

```json
{
  "activityNote": "Corridor activity reflects local time-of-day periods.",
  "at": "2026-06-15T19:30",
  "attribution": [{"source": "osm", "text": "© OpenStreetMap contributors"}],
  "corridors": [
    {
      "activity": 0.87,
      "center": [-90.24312, 38.60751],
      "entry": [-90.24602, 38.60751],
      "geometry": [[[-90.24602, 38.60751], [-90.24022, 38.60751]]],
      "intensity": 0.82,
      "length": 540.0,
      "minDistance": 820.0,
      "minDuration": 185.4,
      "scores": {"food": 0.87, "indie": 0.77},
      "street": "South Grand Blvd",
      "themes": ["food", "indie"]
    }
  ],
  "from": [-90.2555, 38.6075],
  "maxDuration": 1200,
  "meta": {"engine": "sidewinder", "version": "3.6.0", "ms": 28.4, "work": 14200, "maps": [{"region": "north-america", "builtAt": "...", "osmAsOf": "..."}]},
  "mode": "bike",
  "profile": {"start": "direct", "id": "...", "preferences": {}, "modifiers": {}, "estimate": "own"},
  "themes": ["food", "indie"]
}
```

| Field | Means |
|---|---|
| `from` | `[lng, lat]`, snapped to the nearest usable street or path within 500 m. |
| `mode`, `profile`, `preferences`, `modifiers`, `character` | Street choice for the reach tree (`bike` default, or `walk`; `car` answers `400 bad_request`). Defaults to `direct` for both bike and walk so commercial boulevards aren't shadowed behind low-cost quiet detours (send `profile: "safer"`, `"chill"`, or `"explore"` to use another profile explicitly). |
| `sides`, `avoid` | Walking sides and avoid heads-ups, as for `/v1/isochrone`. |
| `maxDuration` | Maximum physical travel time from `from`, in seconds (`60..=3600`, default `1200`). |
| `themes` | Optional list of up to 32 street-character channels to discover (the 6 built-in channels plus any custom channels present in the region's `.char` sidecar). Omitted or empty queries all channels loaded in `.char`. Unknown custom channel names answer `400 bad_request`. |
| `at` | Optional local wall-clock time (`YYYY-MM-DDTHH:MM` or `YYYY-MM-DDTHH:MM:SS`, no UTC `Z` or timezone offset). Evaluates per-corridor `activity` from `tod_periods`, weights corridor ranking by activity, echoes `at` and `activityNote`, and filters `includePlaces` opening hours. |
| `limit` | Optional integer in `1..=20` (default `8`): maximum number of corridors returned. |
| `includePlaces` | Optional boolean, default `false`. When `true` and a place source is mounted, attaches up to 3 deduplicated representative venues per corridor (`corridor: 35 m`, theme-filtered, honoring `at`, bounded by per-corridor polyline, total query, and wall-clock caps) in `corridors[].places`, merging venue credits into `attribution` and place snapshots into `meta.places`. |

**How it works:** runs a single bounded forward street tree (`maxDuration` physical travel time, capped at 1 million settled directions and sharing the isochrone concurrency pool), collects reached active `.char` stretches with score `>= 4/15` on at least one requested theme, groups contiguous stretches by normalized street name (bridging unnamed intersection edges `<= 40 m`) or unnamed waterfront promenades, requires at least `120 m` of contiguous length (or `80 m` for plazas/squares with `intensity >= 0.6`), computes earliest `minDuration <= maxDuration`, caps corridor geometry to at most 12 polylines and 400 vertices per corridor, deduplicates overlapping same-name fragments within `150 m`, and ranks by intensity, length, optional time-of-day activity, and travel time. When the forward tree reaches its 1-million-state limit before exhausting `maxDuration`, `meta.truncated` is set to `true` (omitted when complete). When a region carries no `.char` sidecar, `POST /v1/corridors` returns `200 OK` with `corridors: []`.


## Long trips and `estimate`

A **long leg** is one of 25 km or more in a straight line. How fast it is found depends on the estimate the search has of what's left to ride, which is what `estimate` reports (a route's `profile.estimate`, the same word on every endpoint and on `POST /v1/profiles/prepare`). The estimate never changes which route is cheapest; it changes how long finding it takes, and whether the longest legs are found at all.

| `estimate` | What the search has | For a long leg |
|---|---|---|
| `own` | the profile's own long-trip data, loaded with the map (every built-in in the region's pool), or made on demand for this custom profile | the fastest: seconds at most, often under one |
| `shared` | another profile's data, divided by how much cheaper this profile can make a street (3 times at most) | usually a few times slower than `own`, but a profile that keeps off what its start's data counts on (Safer with `busy` 0.2, say) can be many times slower. A custom profile's own data may be on its way meanwhile (after `prepare`, or after one of its long legs' first search settled 1 M directions), and its legs say `own` once it's made |
| `preparing` | nothing close yet; the server is making this profile's own data, a minute or two in North America | the work limit is doubled (16 M directions); it can still answer `search_exhausted`. Ask again after the data is made and the leg is fast |
| `none` | nothing close, and nothing coming (the region's customizer is off, the key isn't internal, or the server refused for now) | the same doubled limit, and the same risk of `search_exhausted` |

A short trip's answer can say `none` where a long one's says `preparing`: only a long leg, or `prepare`, asks for the data to be made. A long leg asks before it searches when nothing bounds it within 3 times, and after it answers when its first search was costly (1 M directions or more by default, the server's `--customize-after-settled`; counted whether it answered, ran out or its client went away; the detour cap's retries aren't counted, since a profile's own data doesn't speed them up), whatever bounds it. The built-in profiles in a region's long-trip pool are `own`; a built-in with settings (`modifiers`) is `shared` whatever they lower. Scofflaw and Explore walks do not carry hierarchy weights by default and search under the straight-line heuristic; their `estimate` is `none` (Chill walks carry their own weights in the default `--customize` set, or fall back to a certified `shared` `walk-direct` bound when omitted).

**What to expect.** On continental maps with customized hierarchy weights (`sidewinder hierarchy --customize safer,direct,explore,walk-chill,walk-direct,car`), typical 400–1,000 km legs complete in 0.1–1.7 s for Direct, Explore, and Direct walks, and 2–16 s for Safer (whose detour cap retries under steeper distance influence). Searches cap at 8 million settled directions per search (16 million when `estimate` is `preparing` or `none`, 64 million across a leg's retries) before returning `422 search_exhausted`.

A **custom profile's first long leg** can be slow once. `POST /v1/profiles/prepare` when the rider saves it makes the data ahead (56 s and 1.6 GB for a North America profile, measured live); until then the leg answers on the nearest built-in's data, and says `shared` or `preparing`. Prepare makes any custom profile's data, a mild one's too (one bounded within 3 times, which once answered `shared` and made nothing). A wide one (nothing bounds it within 3 times) comes first: mild profiles take at most half of the hour's customizations, and a mild one's data never pushes out a wide one's. Internal keys queue directly; public keys granted the `customize` capability also queue under the server's public isolation limits (when `--customize-public-hits` is enabled); any other key gets the estimate as it stands.


## POST /v1/profiles/prepare

A rider or driver saved a custom profile: make its long-trip data now, so its first long trip is fast. Send what you'd route with, `mode`, `profile`, `preferences` and `modifiers` (each combination of preferences and modifiers is its own profile here), checked as a route's are: any other field or a value out of range is 400 with the same messages. Optional additive fields:

| Field | Means |
|---|---|
| `turnTable` | Optional boolean (`false` by default). When `true`, also requests an exact Turn-Table CCH sidecar (`.tt`) on eligible custom profiles where the server has `--customize-tt` enabled, and includes an additive `"turnTable"` readiness object in the 202 response. When omitted or `false`, the response is unchanged. |
| `sides` | Optional walking-sides override (`true`/`false`), matching `/v1/route` and `/v1/matrix`. Sending `sides: true` for bike or car returns `400 bad_request`. Walking profiles default to `sides: true` (ineligible for turn-tables); pass `sides: false` to prepare an unsided walking turn-table. |
| `region` | Optional target region id (e.g. `"north-america"` or `"europe"`). When omitted, prepares across every eligible region with customization enabled; an unknown region returns `400 bad_request`. |

`mode: "car"` is accepted for keys whose plan permits driving (enforcing the `driving` gate; regions whose graphs lack car ways are skipped). Keyed, counted and admitted like a route (a 429 or 503 `busy` as a route would get). **Internal keys and public keys granted the `customize` capability queue customization** (public scalar weights run when `--customize-public-hits` is enabled; public `.tt` builds run when `--customize-tt-public-per-hour > 0`, both inside separate public queue, hourly-budget, priority, and cache-eviction limits); any other key gets the current read-only status without mutating server caches. It answers at once, 202:

```json
{"id": "p2-1e6a360d01227905", "estimate": "preparing"}
```

When `turnTable: true` is sent, the 202 response keeps `id`, `estimate` (scalar `.w` readiness, run on its own dedicated worker lane so a `.tt` build never delays `.w`), and `meta`, and adds `"turnTable"`:

```json
{
  "id": "p2-1e6a360d01227905",
  "estimate": "preparing",
  "turnTable": {
    "status": "queued",
    "regions": {
      "north-america": "ready",
      "europe": "queued"
    }
  }
}
```

`turnTable.status` aggregates the worst state across target regions: `ready` (prebuilt or cached `.tt` actively serving), `building` (currently building or waiting on an external lock/memory probe), `queued` (waiting behind earlier `.tt` jobs on the turn-table worker lane), `refused` (with `reason` such as `not_in_plan`, `public_disabled`, `not_custom`, `queue_full`, `hourly_limit`, `public_limit`, `cache_full`, `in_use`, `disk_full`, `cooldown`, `failed_cooldown`, or `hash_collision`, plus `message`), `disabled` (`custom_tt_disabled`), or `ineligible` (`sided_walk`, `dynamic_car_turns`, `alleycat`, or `negative_turns`, checked before quota checks).

(Missouri, 2026-11-11: `{"mode": "bike", "profile": "safer", "preferences": {"parks": 5, "vibrant": 5}}`; the same request two seconds later answered `own`. North America would take a minute or two.)

`id` is the profile's, as a route's `profile.id`. `estimate` is over the regions whose customizer is on, the worst of them: `own` (made already, or a built-in's own), `preparing` (queued or being made, for any custom profile: one whose long legs are bounded within 3 times meanwhile too, though its routes say `shared` until it's made; while a map rebuild runs or memory is short it waits, and can say `preparing` for up to an hour before it's made or given up), `shared` (nothing coming for now, as for `none` below, but its long legs are bounded within 3 times meanwhile), or `none` (nothing coming: no region's customizer is on, the key isn't internal, or the server refused it for now: every kept profile used in the last 10 minutes, the hour's customizations made (6 by default, at most 3 of them for mild profiles), every kept profile a wide one's (for a mild one), a full queue or too little disk; ask again in 10 minutes; a profile whose customization failed waits an hour). Nothing waits on it, and calling it again is harmless: a profile queued or made is never made twice. The server keeps a few such profiles per region and forgets the least recently used first, and every one when the region's map is rebuilt; a profile forgotten is made again when a long leg or prepare asks.


## Transit

Transit endpoints are mounted when `sidewinder serve` runs with `--transit` and a `<map>.swmap.transit` timetable linked to the region's map is loaded alongside it. All transit endpoints use the same authentication, origin checks, and admission rules as routing endpoints.

### POST /v1/transit

Plans public transit trips combining scheduled rides (RAPTOR) with street access, transfers, and egress routed under the rider's exact walking or cycling profile.

```json
{
  "from": [-90.2432, 38.6036],
  "to": [-90.1994, 38.6270],
  "mode": "walk",
  "profile": "chill",
  "departAt": "2026-11-03T08:15:00-06:00",
  "take": ["train", "bus"],
  "options": 3
}
```

| Field | Means |
|---|---|
| `from`, `to` | Required `[lng, lat]` origin and destination points. |
| `mode`, `profile`, `preferences`, `modifiers` | Street choice for access/egress legs: `mode` is `"walk"` (default) or `"bike"` (bike carried aboard vehicles that permit bikes). |
| `departAt` / `arriveBy` | Optional ISO 8601 timestamp with timezone offset (e.g. `2026-11-03T08:15:00-06:00`). `arriveBy` takes precedence if both are sent; omit both to depart now. |
| `speed` | Optional travel pace in m/s (`0.5`–`2.0` on foot, `2.5`–`9.0` by bike). |
| `take` | Optional list of transit vehicle kinds to ride: `"train"`, `"bus"` (default: `["train", "bus"]` on foot, `["train"]` by bike). |
| `options` | Optional maximum number of journey options to return (`1`–`5`, default `3`). |
| `sides`, `avoid` | Optional walking-side toggle and heads-ups, applied to street access/egress legs as on `/v1/route`. |

**Response:**

```json
{
  "options": [
    {
      "leaveAt": "2026-11-03T08:16-06:00",
      "arriveAt": "2026-11-03T08:42-06:00",
      "duration": 1560,
      "distance": 5120,
      "rides": 1,
      "legs": [
        {
          "kind": "walk",
          "from": {"name": "Start", "coord": [-90.2432, 38.6036], "time": null},
          "to": {"name": "Grand Station", "coord": [-90.2351, 38.6295], "time": null},
          "geometry": {"type": "LineString", "coordinates": [[-90.2432, 38.6036], ...]},
          "distance": 420,
          "duration": 310,
          "steps": [...],
          "classes": [...],
          "infra": [...],
          "crossings": [...],
          "ascent": 4
        },
        {
          "kind": "train",
          "line": {"name": "Red Line", "short": "RL", "color": "#E31837", "textColor": "#FFFFFF", "agency": "Metro", "feed": "stl"},
          "toward": "Shiloh-Scott",
          "from": {"name": "Grand Station", "coord": [-90.2351, 38.6295], "time": "2026-11-03T08:23:00-06:00"},
          "to": {"name": "Civic Center", "coord": [-90.2032, 38.6251], "time": "2026-11-03T08:36:00-06:00"},
          "stops": [{"name": "Grand Station", "coord": [-90.2351, 38.6295], "time": "2026-11-03T08:23:00-06:00"}, ...],
          "geometry": {"type": "LineString", "coordinates": [...]},
          "distance": 4180,
          "duration": 780,
          "bikes": "yes"
        }
      ]
    }
  ],
  "profile": { ... },
  "attribution": [
    {"source": "osm", "credit": "© OpenStreetMap contributors", "licence": "ODbL-1.0", "url": "https://www.openstreetmap.org/copyright", "licenceUrl": "https://opendatacommons.org/licenses/odbl/1-0/"},
    {"source": "copernicus-dem", "credit": "Elevation: Copernicus DEM", "licence": "Copernicus-DEM", "url": "...", "notice": "..."},
    {"source": "transit:stl", "feed": "stl", "credit": "...", "licence": "..."}
  ],
  "meta": {"engine": "sidewinder", "version": "3.3.0", "ms": 48.2, "work": 21450, "maps": [...], "transit": {...}}
}
```

- **Attribution:** `attribution` lists the base OpenStreetMap credit (and Copernicus DEM when the map carries elevation), followed by one entry per transit feed ridden in the returned `options` (identified by `feed` and `source: "transit:<feed>"`).
- **Bikes:** a ride leg's `bikes` is `"yes"`, `"no"`, or `"unknown"`. When `mode: "bike"` is sent, only trips whose bike rule permits carrying a bike are boarded.
- **Errors:** `422 off_map` when endpoints fall outside loaded maps, `422 not_near` when an endpoint cannot snap to a street, `422 no_transit` when no timetable covers the area/date or no scheduled trip connects the endpoints.

### GET /v1/transit/board

Returns the upcoming departures (within 24 hours of `time`) for lines serving stops near a point. Metered and queued like routing endpoints.

**Query parameters:**

| Parameter | Means |
|---|---|
| `at` | Required `lng,lat` coordinate (e.g. `?at=-90.2351,38.6295`). |
| `time` | Optional ISO 8601 timestamp with offset (defaults to now). |
| `radius` | Optional search radius in metres (`> 0` and `<= 300`, default `150`). |

**Response:**

```json
{
  "name": "Grand Station",
  "lines": [
    {
      "kind": "train",
      "name": "Red Line",
      "short": "RL",
      "toward": "Shiloh-Scott",
      "color": "#E31837",
      "textColor": "#FFFFFF",
      "departures": ["2026-11-03T08:23:00-06:00", "2026-11-03T08:43:00-06:00"]
    }
  ],
  "attribution": [{"source": "transit:stl", "feed": "stl", "credit": "...", "licence": "..."}],
  "meta": {"engine": "sidewinder", "version": "3.3.0", "ms": 1.4, "maps": []}
}
```

### GET /v1/transit/sources

Lists each loaded region's transit timetable build window and feed credits/licences visible to the caller's audience. No API key is required for public feeds (even when keys are configured); passing a valid key returns that key's audience and plan (enforcing browser-key origins and any `transit` capability gate), and passing an invalid, revoked, or duplicate `Authorization` header returns `401 unauthorized`. Keyless local servers (started with no keys) receive internal access. Unmetered: requests do not consume plan limits or usage. Responses carry `Cache-Control: private, max-age=300` and `Vary: Authorization` (plus `Access-Control-Allow-Origin: *` and `Vary: Origin` for unauthenticated requests on a keyed server with a valid allowed-scheme `Origin`, or CORS headers for matched browser keys).

**Response:**

```json
{
  "regions": [
    {
      "region": "north-america",
      "builtAt": "2026-11-03T05:00:00Z",
      "validUntil": "2026-11-10",
      "feeds": [
        {
          "id": "stl",
          "name": "Metro Transit",
          "credit": "Transit data provided by Metro",
          "licence": "CC0-1.0",
          "validFrom": "2026-11-01",
          "validTo": "2026-12-15",
          "updatedAt": "2026-11-02T12:00:00Z"
        }
      ]
    }
  ],
  "meta": {"engine": "sidewinder", "version": "3.3.0", "ms": 0.2, "maps": []}
}
```

- **Restricted feeds:** feeds marked `clients: "internal"` in a multi-feed ledger are excluded from trips, station boards, `/v1/transit/sources`, `/v1/coverage`, and credits for non-internal keys and unauthenticated requests on a keyed server; `validUntil` on `/v1/transit/sources` and `/v1/coverage` is computed over only the feeds visible to the caller's audience (`null` when no visible feed sets `validTo`), while `/v1/health` remains unfiltered.
- **Coverage:** `/v1/coverage` returns audience-filtered routing and transit availability per point or region (including `?rows=1` for transit cells). Each map's entry in `/v1/health` also carries `transit` (`feeds`, `validUntil`, and `coverage`, with `rows` included when `?coverage=1` is passed).
- **Last departure:** see [POST /v1/transit/last-departure](#post-v1transitlast-departure) below.


## POST /v1/journey

`POST /v1/journey` plans with share bikes: `modes: ["share"]`, or `["transit", "share"]` (either
order). It takes `from` and `to` as `[lng, lat]`, and its street choice per mode: **`walk`** and
**`bike`**, each `{"profile": ..., "preferences": {...}}` for that mode's legs (defaults `chill` and
`safer`), and the trip's `modifiers` (all three may be sent: each applies to its own mode's
legs), with `sides` (walks only) and `avoid`. The answer's `profiles` echoes both. `departAt` or `arriveBy` is ISO 8601 with an
offset; arriveBy takes precedence, as on transit. Omit both to leave now.
`options` is 1–5 (default 3). `speed` uses transit's walking pace rules;
`bikeSpeed` is a positive maximum riding pace in m/s. `shareBike` is `classic`
(default) or `electric`, at the system's planned pace (Lyft's systems: 10.5 and
14.8 mph, from Divvy's trip history; 10 and 14 mph for a system without its own),
never faster than `bikeSpeed`. Unlock (2 minutes) and docking (1 minute) are provisional.

Systems served (2026-11-09), all docked: Divvy (Chicago), Citi Bike (New York),
Bay Wheels (San Francisco Bay Area), Bluebikes (Boston) and Capital Bikeshare
(Washington) for every key; Biketown (Portland) for internal keys only, until its
data licence is read. Health's keyed `share` entry lists what a key can see.

`docks: {"empty": ["station_id"], "full": ["station_id"]}` excludes pick-ups
and drop-offs respectively. These are the system's stable GBFS station ids.
There are no live bike counts. Only loaded systems offering the planned bike
type and visible to the key are searched. Internal systems are invisible to
public keys, including diagnostics. This endpoint is registered without
`--share` too. Without loaded docks, share-only requests answer `no_share`;
transit/share requests fall back to plain transit.

The response is `{options, attribution, meta, profiles}`. Options have the transit
fields `leaveAt`, `arriveAt`, `duration` (seconds), `distance` (metres), `rides`
(0 for share-only), and `legs`. A share option has walk/bike/walk legs; walks and
the bike carry street geometry, steps, classes, infrastructure, crossings when
available, and ascent. Times are emitted in UTC. The bike leg adds:

- `vehicle: {shared: true, system, name, type: "bike", planned, offers}`.
- `from.dock` and `to.dock`: `{system, id, capacity, rental}`; `rental` is the
  feed's platform-to-URL object. Endpoint names and coordinates describe docks.
- `unlock` and `dockTime` in seconds, already included in the bike leg duration.
- `alternatives: {from: [...], to: [...]}`: up to two entries per end, each
  `{dock, name, extra}` with extra seconds, retaining the other end. Lists may
  be empty. Pick-up backups check the next two nearest eligible docks with
  point routes, because the labelled tree retains only one pick-up at a
  drop-off; drop-off backups come from routed candidates. Options and backups
  rank by walk seconds plus pace-scaled bike model cost plus unlock/docking
  seconds. A quicker but costlier backup can have negative `extra`.
  No extra tree is run.

Walking wins if viable routed share options would take longer. Without a
viable share option, the answer is `no_share`, regardless of walk length.
Each of `docks.empty` and `docks.full` allows at most 500 ids (including
duplicates); exceeding either limit returns 400. Walks to docks
are bounded at 10 minutes; riding at 45 minutes, excluding unlocking/docking.
Options prefer distinct pick-up and drop-off docks, never repeat a dock pair,
and use a pick-up at most twice unless the bounded candidate pool has no other
choice. Returned options are ordered by model cost, not duration.
Search considers at most 64 docks per end and two systems, ordered by walking
access. Docks are placed within 100 m under the request metrics before either
dock or system shortlisting;
a per-tree work stop retains only proven-final bike targets. Request budget
and cancellation errors still propagate. Geometry is checked for at most `options + 4` tree candidate dock pairs,
plus two pick-up alternatives per pair; these also supply variety.
`attribution` contains OSM, Copernicus and exactly the share systems used by
returned options (`source: "share:<system>", credit, licence, url, updatedAt`, in the
one shape: `licence` is `unknown` where a system's licence facts have no kind).
A walk-only answer has no share credit. `meta.share` reports visible searched
`systems`, `pickups`, `dropoffs`, `treesMs` and `legsMs`.

Errors use the existing problem shape: 400 for invalid modes or fields;
422 `no_share`, "There's no share bike for that trip.", when no visible system
has reachable eligible docks at both ends (including excluded docks).
A short walk outside share coverage still gets `no_share`.
Other map, snap, admission and search errors are as on transit. Unsupported
modes name `/v1/route` and `/v1/transit` as the existing alternatives.

For transit with share, `take` accepts `train` and/or `bus`, as on transit;
no bike is carried aboard. Walking remains available at every stop. Share
access and egress each allow a 10-minute endpoint walk, a 20-minute bike ride,
and a 5-minute walk between dock and stop. At most 64 endpoint docks and two
systems per end seed the search. At most 64 dock-to-stop walks are computed per
end per request, split equally between shortlisted systems. Pre-ranking filters
stops to the request's `take` modes and visible feeds, keeps the fastest dock
per distinct rail/ferry station within five-minute crow-fly walking range
(heavy rail and ferries before urban metro/tram, up to half the budget when
buses are also requested), and spreads remaining slots across ~300 m spatial
cells by time to reach the dock plus straight-line walking time to its nearest
linked stop.
The estimate ranks docks only; every returned chain requires a routed walk.
The quicker chain at each stop wins; ties retain walking. The chosen chain is
routed into walk/bike/walk legs before or after the transit rides. It may appear
at one end, both ends, or neither. Transit options rank by time and use transit's
local-time option timestamps. Bike alternatives are empty in this mode.
Share credits name only systems in returned legs. If neither end has a usable
share chain, the answer contains plain transit options, as `/v1/transit` would
for the same request, rather than `no_share`. When share options win, the best
transit-only option is retained as a no-bike fallback when `options >= 2` and
the plain pass succeeds, with the same leg
shape as other options without a share leg. It replaces the last share option
if needed to stay within `options`. With `options: 1`, the share pass keeps
its best option. Final options are sorted by earliest arrival for depart-at
or latest departure for arrive-by, with transit’s tie-breaks. A failed plain
pass does not discard successful share options.
`no_transit` covers absent service or unroutable final journeys. An exhausted
per-tree allowance keeps only proven-final forward bike answers; an incomplete
backward share tree is discarded, retaining walking. Request cancellation and
total budget exhaustion propagate unless the optional plain pass fails after
a share answer has already completed.

## GET /v1/health

Returns server liveness, engine version, available modes/profiles/preferences, and loaded maps. For public and keyless requests, `GET /v1/health` returns a **compact** payload omitting per-cell `coverage.rows` so health probes stay small; pass `?coverage=1` (or `?coverage=true`) to include the full 0.1° coverage run-length rows. Authenticated internal keys include `coverage.rows` by default and may pass `?coverage=0` (or `?coverage=false`) to request the compact form.

```json
{
  "ok": true, "engine": "sidewinder", "version": "3.6.0",
  "source": "https://github.com/sidewindermaps/sidewinder",
  "modes": {
    "bike": {
      "profiles": ["safer", "direct", "explore", "scofflaw", "blank"],
      "preferences": ["primary", "secondary", "tertiary", "residential", "service", "alleys", "cycleways", "paths", "steps", "fastRoads", "parks", "vibrant", "indie", "nightlife", "food", "culture", "waterfront", "sights", "busy", "crossings", "turns", "detour", "hills"],
      "takes": {"safer": ["primary", "...", "hills"], "direct": ["...every one but crossings"], "explore": ["...every one"], "scofflaw": ["alleys", "hills"], "blank": ["...every one"]},
      "renamed": {}
    },
    "walk": {
      "profiles": ["chill", "direct", "explore", "blank"],
      "preferences": ["primary", "secondary", "tertiary", "residential", "service", "alleys", "paths", "steps", "parks", "vibrant", "indie", "nightlife", "food", "culture", "waterfront", "sights", "busy", "crossings", "detour", "sidewalks", "hills"],
      "takes": {"chill": ["..."], "direct": ["..."], "explore": ["..."], "blank": ["..."]},
      "renamed": {}
    },
    "car": {
      "profiles": ["fastest", "no-highways", "fewer-turns", "blank"],
      "preferences": ["motorways", "trunks", "primary", "secondary", "tertiary", "residential", "service", "tolls", "ferries", "turns", "detour"],
      "takes": {
        "fastest": ["motorways", "trunks", "primary", "secondary", "tertiary", "residential", "service", "tolls", "ferries"],
        "no-highways": ["motorways", "trunks", "primary", "secondary", "tertiary", "residential", "service", "tolls", "ferries"],
        "fewer-turns": ["motorways", "trunks", "primary", "secondary", "tertiary", "residential", "service", "tolls", "ferries", "turns"],
        "blank": ["motorways", "trunks", "primary", "secondary", "tertiary", "residential", "service", "tolls", "ferries", "turns", "detour"]
      },
      "renamed": {}
    }
  },
  "maps": [
    {"region": "north-america", "builtAt": "2026-10-13T17:25:00Z", "osmAsOf": "2026-10-12T20:21:35Z",
     "coverage": {"bbox": [-95.777289, 35.9026041, -89.086565, 40.755888], "cell": 0.1}}
  ]
}
```

- `source`: top-level URL of the engine's source repository (`"https://github.com/sidewindermaps/sidewinder"`), present in both public and internal health responses.
- `modes`: each mode's profiles, preferences, and which preferences each profile accepts (`takes`). `modes.car` appears whenever driving is available (always on keyless local servers, for internal keys, and whenever a plan enables driving).
- `maps`: one entry per loaded regional map, with `region`, `builtAt`, `osmAsOf`, `coverage`, and `transit` where a timetable is loaded. Maps built with car roads add `carRoads: true` (indicating `rampCrossings` is populated).

Internal health (a valid key on an internal plan) adds, to each `maps` entry, `source`, `elevation`, `junctions`, `stretches`, `resident`, `estimate`, and `driving: true` where car facts exist; and at the top level `clientStore` (`"current"` or `"last-good"`), `hierarchy`, and (when `--customize` or `--customize-tt` is enabled) `customizer`. Non-internal keys and keyless requests receive public health; duplicate `Authorization` headers receive 401.

`estimate` (internal only) reports the long-trip heuristic active per model on that map (e.g. `"safer hierarchy own, direct hierarchy own, ..."` or `"straight line"`).

`customizer` (internal only) appears when on-demand customization is enabled: per region, `{"files": 2, "cached": 1, "publicCached": 0, "preparing": 0, "made": 3, "publicMade": 0, "deferred": 0, "lastDeferred": null, "refused": 0, "publicRefused": 0, "failed": 0}`. When `--customize-tt` is enabled for a region, its `customizer.<region>` entry adds `turnTables` (`{"files", "cached", "publicCached", "queued", "building", "bytes", "frontalBudgetMb", "made", "publicMade", "deferred", "lastDeferred", "refused", "publicRefused", "failed"}`) and its `hierarchy.<region>` entry adds `turnTablesCached` and `turnTablesPreparing`. When `--customize-tt` is off (the default), those fields are omitted.

**Coverage rows (`?coverage=1` / `?coverage=0`):** For public and keyless requests, `maps[].coverage` (and `maps[].transit.coverage`) omits `rows` by default, keeping `bbox` and `cell` so `GET /v1/health` stays lightweight for monitors and load balancers; pass `?coverage=1` (or `?coverage=true`) to include the run-length encoded 0.1° `rows` array (`[y, x_from, x_to]`). For authenticated internal keys, `rows` is included by default unless `?coverage=0` or `?coverage=false` is passed.

- A server with one map has one `maps` entry. Only internal keys receive `resident` (share of search sections resident in RAM, `0`–`1`, refreshed every 30 s).
- `coverage` (with `?coverage=1`) lists every 0.1° cell (~10 km) holding at least one junction, numbered by `floor(lng / cell)` and `floor(lat / cell)`. A trip with a point outside covered cells returns `422 off_map`, so clients can pre-check locally:

```python
def covered(c, lng, lat):
    x, y = math.floor(lng / c["cell"]), math.floor(lat / c["cell"])
    return any(r[0] == y and r[1] <= x <= r[2] for r in c["rows"])
```

With `serve --share`, health also includes a top-level `share` array, one entry
per configured map: `{region, builtAt, systems: [{id, name, docks, dropped,
updatedAt}]}`. Internal-plan keys see all systems; public keys and unkeyed
requests see public systems only.
`docks` counts docks snapped within 100 metres for both foot and
bike; `dropped` counts those that failed either snap. An unloaded entry has
`{region, systems: []}`. Without `--share`, `share` is omitted.
`--share` accepts repeatable regional JSON files or a directory containing
`<region>/current.share.json`. With several maps, a file must be named
`<region>.share.json` or `<region>/current.share.json`. Links and files are checked
every 60 seconds; a broken replacement keeps the last good snapshot.

### Several regions

A server can load several maps, one per region (`serve --graph` once for each). Regional maps can overlap across borders so trips near seams fit cleanly on either map.

- **Regions:** set with `build --region <name>`; a map built without `--region` defaults to its filename stem (`lima.swmap` becomes `lima`).
- **Which map a trip goes on:** one map for the whole trip when one has every point, the one whose region holds the start first. Otherwise each leg goes on the map whose region holds its start and that has its end, or failing that, the one whose region holds its end and that has its start; the trip changes map at that stop, and the answer reads as one trip. A leg no map has both ends of answers `off_map`.
- **Transfers at a stop:** when consecutive maps snap to different places, the answer keeps both points and counts the gap in its distance and time (at walking pace), as part of the next leg's first step: no instruction of its own. Snaps more than 50 m apart return `disconnected_maps`. This checks their separation; it does not establish that the short transfer crosses open ground.
- **Caching:** an answer depends on the build of every region whose `coverage` holds any of the trip's points, so a cache key from `/v1/health` should take the `builtAt` of each of them. That covers the overlap, without knowing which map a leg used.

## GET /v1/coverage

Returns audience-filtered routing, transit, and mounted-extension coverage from precomputed in-memory tables, without taking a worker or touching disk. No API key is required for public coverage: on a keyed server, requests without `Authorization` receive the public audience (hiding internal feeds, with `"car"` listed only when a configured plan offers driving, matching `/v1/health`); passing a valid key returns that key's audience and plan (enforcing browser-key origins); passing an invalid, revoked, or duplicate `Authorization` header returns `401 unauthorized`. Keyless local servers (started with no keys) receive internal access. Unmetered: requests do not consume plan rate, concurrency, daily, or monthly quotas. Successful responses carry `Cache-Control: private, max-age=300` and `Vary: Authorization` (plus `Access-Control-Allow-Origin: *` and `Vary: Origin` for unauthenticated requests on a keyed server with a valid allowed-scheme `Origin`, or CORS headers for matched browser keys).

**Query parameters:**

| Parameter | Means |
|---|---|
| `at` | Point lookup as `lng,lat` (e.g. `?at=-77.03,38.90`). Mutually exclusive with `region` and `rows`. |
| `region` | Filter the regional summary to one loaded region (e.g. `?region=europe`). Answers `404 not_found` if no loaded graph, timetable, or mounted extension serves that region. |
| `rows` | Optional `1`/`true` or `0`/`false` (default `0`). When `1`/`true`, adds transit's `cell` (`0.1`) and run-length encoded 0.1° `rows` (`[[lat_cell, lon_start, lon_end], ...]`) for the caller's audience. Street cells stay in `/v1/health`. |

Malformed or out-of-range coordinates, invalid `rows` values, duplicate or unknown parameters, empty `region`, or combining `at` with `region` or `rows` answer `400 bad_request`.

**Point response (`GET /v1/coverage?at=-77.03,38.90`):**

```json
{
  "at": [-77.03, 38.9],
  "routing": {
    "available": true,
    "region": "north-america",
    "profiles": ["bike", "foot", "car"],
    "builtAt": "2026-11-04T05:38:30Z",
    "osmAsOf": "2026-11-02T21:21:26Z"
  },
  "transit": {
    "available": true,
    "region": "north-america",
    "validUntil": "2026-11-18",
    "builtAt": "2026-11-05T05:21:00Z"
  },
  "engine": {"name": "sidewinder", "version": "3.3.0"}
}
```

- Each block names its own `region` (since regional graphs overlap across borders; overlaps prefer the owning region).
- When nothing serves that point for a block, it is `{"available": false}` with no extra fields.
- `routing.profiles` lists `["bike", "foot", "car"]` whenever the caller's grant permits driving (including keyless local servers, or unauthenticated requests on a keyed server when a configured plan offers driving) and the loaded graph carries car ways, and `["bike", "foot"]` otherwise.
- `transit` reflects only feeds visible to the caller's audience: for a public key or an unauthenticated request on a keyed server, a cell served only by internal feeds returns `{"available": false}`, identical to an unserved cell.
- Mounted extension families (when enabled) splice their own top-level blocks alongside `routing` and `transit`.

**World or single-region response (`GET /v1/coverage` or `GET /v1/coverage?region=north-america&rows=1`):**

```json
{
  "regions": {
    "north-america": {
      "routing": {
        "available": true,
        "profiles": ["bike", "foot", "car"],
        "builtAt": "2026-11-04T05:38:30Z",
        "osmAsOf": "2026-11-02T21:21:26Z",
        "bbox": [-168.0, 14.5, -52.6, 71.5]
      },
      "transit": {
        "available": true,
        "builtAt": "2026-11-05T05:21:00Z",
        "validUntil": "2026-11-18",
        "feeds": ["cta", "mta"],
        "bbox": [-123.3, 25.7, -71.0, 49.3],
        "cell": 0.1,
        "rows": [[385, -903, -903]]
      }
    }
  },
  "engine": {"name": "sidewinder", "version": "3.3.0"}
}
```

- `cell` and `rows` appear under `transit` only when `?rows=1` (or `?rows=true`) is passed and `transit.available` is `true`.
- When a region has no timetable, `--transit` is off, or all of its feeds are restricted for the caller's audience, `transit` is `{"available": false}`.

## POST /v1/transit/last-departure

`POST /v1/transit/last-departure` takes only `from`, `to` (lng, lat),
and `serviceDay` (`YYYY-MM-DD`). It is read-only, behind the existing transit
switch, authentication, Access filtering and worker limits. It does not change
`/v1/transit` or any existing response. It currently searches walking access at
5 km/h, up to 45 minutes at each end including the boarding buffer, all supported
transit modes, and at most six rides. It does not accept bike or rider settings.

The response has `status`, `serviceDay`, `timezone`, `searched`, and `attribution`:

- `lastDeparture`: `departure` is when to leave the origin and `arrival` is when
  to reach the destination (ISO times with offsets). The first boarded ride
  may belong to the next GTFS service day when late-night service continues
  past midnight without a gap over two elapsed hours (or when a feed's agency
  timezone sits east of the origin or an access walk starts before midnight).
  Once service has an overnight break of more than two elapsed hours, morning
  trips on the next service day beyond that break are not claimed. `serviceDay`
  still names the requested night, not necessarily the first ride’s GTFS date.
  This is scheduled service, not a realtime guarantee.
- `throughNight`: a journey from that service day exists, and usable departures
  continue from local midnight to 06:00 the next morning with no gap over two
  elapsed hours. There is no meaningful last departure under this explicit
  overnight definition.
- `noService`: no journey from that service day connects the endpoints within
  the published search limits. It does not mean no vehicles run in the city.
- `unknown`: `reason` explains why the timetable cannot establish an answer.
  Missing provenance, non-exact frequency service, incomplete calendars or stop
  times, a service day beyond the horizon, and exhausted work fail closed.
  No accessible served stops also returns unknown (without a searched interval).
  Each check counts only what could change this answer
  (below).

The timezone is that of the quickest accessible, allowed origin stop. The
horizon starts at GTFS's service-day origin (local noon minus twelve elapsed
hours), permits first boarding until next-day noon, and arrivals three hours
later. `searched.from` and `searched.to` publish that absolute interval;
`maxJourneySeconds` is 10,800, `maxRides` is six, and `accessSeconds` is 2,700.
Access can start before the first-boarding interval. Overnight continuity walks
forward from local midnight to local 06:00 in steps of at most two elapsed
hours, so clock-change nights cover five or seven elapsed hours. A longer day
or a journey the bounded search cannot resolve yields unknown, not an invented
last departure. When the latest journey found takes over three hours, the
search looks again for one arriving within three hours of it, up to four more
times; still unsettled, the answer is `journey_exceeds_limit`. Once a last
departure is settled, a forward pass from that departure time reports its
earliest arrival. If the bounded overnight walk cannot settle before its step
limit, the answer is `unknown` with `later_departure_on_next_service_day`.

A rider checking at 00:30 sends the previous `serviceDay` to ask about the night
still in progress. The answer covers only what that client key can see; it must
not be presented as the last service across feeds unavailable to that key.

Only allowed feeds can participate or receive credits. **What counts:** a route counts when a ride on it fits in a journey of at most three
hours between these ends, by lower bounds on the time from the start to each
stop and from each stop to the finish (walks, rides at their quickest and
footpaths, without waits). Such routes running near the service day are
searched and credited, and every such route's feed must have a calendar
covering the night (so a feed whose calendar has run out refuses rather than
reading as no service). Trips run on approximate headways (`exact_times` 0)
are never ridden: their times are generated. Then, unless the answer is
`throughNight` (more trips could only add journeys): a feed that dropped trips
for times that go back or are missing at an end refuses if any of its stops is
within three hours of either end (the timetable doesn't say where those trips
run); and an approximate-headway trip on a route that counts refuses if it
could run after the departure claimed (or in an overnight interval with none,
or at all for `noService`), taking it to run from its first generated
departure to its last plus the greatest gap between them; with a single
generated departure, on its dates at all. `service_day_exceeds_horizon` now refuses two things: a `noService` when a
trip of the service day first boards outside the searched interval, and a
departure that would be claimed after local 06:00 the next morning (a trip of
the service day running on into it, such as a long-distance train on its
second day, or a feed whose operating day ends in the morning): the next
day's service has begun, so it isn't the night's last. Next to a departure
claimed before 06:00, a trip boarding outside the interval can't matter: it
leaves before it, or after next-day noon. A journey over three hours doesn't
count: the answer is the latest departure whose journey is within the limit,
and when every connection is longer, it is `noService`. This endpoint assesses the supported feeds and modes in the
loaded timetable, not the completeness of local transit coverage. Old
timetables return `unknown` with `missing_service_provenance`.
