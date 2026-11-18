# OpenStreetMap tags Sidewinder reads

An inventory of the code at `80bee69` (2026-10-16). This describes what a new map build reads, including gaps; it does not establish what is tagged on any particular live street. The lone-track direction rule was updated on 2026-10-17 for #48. Access and surface reading below includes #56, #57, #60 and #62 (2026-10-18); these take effect on rebuilt maps. The #55 pushing check uses pedestrian direction bits already stored on existing maps.

Sidewinder first turns tags into facts in the graph, then prices those facts for each trip. Retaining a tag does not mean using it, and classifying a bike facility does not grant access to ride it. Missing data is not evidence that a street has no facility, no traffic or no barrier.

## Car junction arms and busways (#91 Step 1, #93)

These changes take effect on rebuilt maps. Builds write internal metadata
`car_roads: true`; without it, median links, merged crossings, CLI arm
explanations, bridge selection, elevation-cell junction counts and elevation-hole
street totals use their original rules. The marker is
absent from HTTP responses (including health) and landmark stamps. Existing-map
answers pass the compatibility proof in MEASUREMENTS. No car model,
car sidecar, car snapping, format or landmark-stamp change is included.

| Change | What the build or rider reads |
|---|---|
| Car-only ways | `car::access` takes the first of `motorcar`, `motor_vehicle`, `vehicle`, `access`. Ordinary car roads default open; private/destination/delivery/customers/residents/permit/unknown are ends-only; other values close them. Tracks require explicit access; pedestrian streets require a motor-vehicle permission. Busways are never retained for cars. Areas, impassable ways and emergency-access service roads stay out. |
| Kept closed arms | Motorways, ramps, private/destination streets and other car roads closed to both travellers are retained with `W3_CLOSED`, no bike/foot flags and zero priorities. Car-only ferries are retained too. Private driveways stay out; private service roads keep Alleycat access and bans. Dated rider closures cannot reopen via Alleycat. |
| Junction splitting | Closed car-only arms split streets without street context; country-closed trunks become ordinary arms too. Private service roads do not. Crossing prices are unchanged. |
| `highway=busway` | In `ROUTABLE`; bikes require `bicycle=yes/designated/permissive`, walkers require the corresponding `foot` value. Ordinary direction and surface rules apply; admitted bikes start from 18 km/h. General access or motorcar permission alone cannot admit a busway. |
| Node bike restrictions | Skip a restriction only when a named from/to way has neither `W_BIKE` nor Alleycat access; count it as `not_bike`. The importer and model share `cost::alleycat_opens_way`: private, footway, alley or pedestrian liberty, without `W3_CLOSED`, motorway/steps class, `mtb > 2` or `sac > 1`. Keep bans on all those liberties, including bicycle-forbidden Castro Street. A walking-only busway has no such liberty and is still skipped. Directional model limits, via-way and walking rules stay unchanged. |
| Median links | Car-only arms neither end chains nor continue roads through them. Trunks retain the previous rule so existing closed trunks behave as before. |
| `traffic_signals=ramp_meter` | Clear the node's light flag before the crossing and near-signal indexes are built; it is not a rider's crossing light. |
| Bridges in crossing detection | On marked maps, only `W_BRIDGE` ways with `W_BIKE`, `W_FOOT` or `W3_PRIVATE` enter the bridges grid and crossing-data export. A car-only viaduct cannot suppress the street-level crossing beneath it. Grids 3 records this selection; marked maps with older grids rescan. Unmarked maps keep the old selection and may lend grids 1/2. |
| First-rebuild elevation | Regional rebuilds snapshot the old-map cells list used for elevation downloads. `holes` failures in new squares outside that list are reported and passed until the next rebuild; failures in downloaded squares still reject the map, apart from the existing unpublished-tile exception. New-map cells are recorded for the next download. |
| Coverage and elevation density | On marked maps count junctions with bike/foot access or `W3_PRIVATE` arms. On unmarked maps `cells` counts every junction as before. It still lists every square with a line point, including car roads. Existing maps' runtime coverage fallback is unchanged. |
| Missing heights | On marked maps `holes` reports car-only kilometres separately, like ferries; they cannot fail a square. Unmarked maps keep their original street totals and height verdict. The regional rebuild uses this gate. |
| Splits, climbs and curvature | Unchanged: each newly split stretch has its climb and curvature worked out again. This can change a rebuilt map's costs. |
| Small islands | Unchanged: the 200-stretch boundary counts stretches, so new splits can move a component over it. The measured Missouri and California components near 200 stay on the same side of the boundary. |
| Walking map areas | Unchanged: retained motorways count as busy roads, so nearby paths can gain the beside-busy flag. Measured with sides and areas in MEASUREMENTS. |
| Merged crossings | Share the median-link predicate: ignore arms with no bike or foot access and `W3_CLOSED`, except trunks. Private roads and cycleways closed to foot retain the previous naming/blocking behavior. |
| Duplicate coordinates | Unchanged: a snap exactly on a junction can still produce a zero-length piece. The separate fix would change existing-map answers and is left out. |

## Reading the inventory

Source paths below use these short names:

| Name | Source and job |
|---|---|
| `osm` | [build/src/osm.rs](../crates/build/src/osm.rs): `keep_key`, `routable_ways`, `node_flags`, `Relations::read`, `Extract::read_on`; PBF selection and retained way keys |
| `tags` | [build/src/tags.rs](../crates/build/src/tags.rs): access, direction, speed, priority and stored way facts |
| `countries` | [build/src/countries.rs](../crates/build/src/countries.rs): `rules_for`, `Countries::find`; border-based country rules |
| `conditional` | [build/src/conditional.rs](../crates/build/src/conditional.rs): `condition`, `override_for`; whole-day access at build time |
| `areas` | [build/src/map_areas.rs](../crates/build/src/map_areas.rs): `extract`, `Areas::read`, `flags`, `path_names`; parks, places and nearby streets |
| `types` | [core/src/kinds.rs](../crates/core/src/kinds.rs): `RoadClass::from_highway`, `traffic_level`, `is_rough` |
| `cost` | [core/src/cost.rs](../crates/core/src/cost.rs): `Params::builtin`, `Metric::compute`, `compute_foot`, `turn`; routing costs |
| `crossings` | [core/src/crossings.rs](../crates/core/src/crossings.rs): crossing reports from stored facts and geometry |

Unless stated otherwise, listed way keys reach `tags` through `osm::keep_key`. Nodes and relations are read directly, without that way whitelist. Areas read the extract in a pass of their own (`map_areas::read_extract`). Country boundaries are bundled GeoJSON, not tags taken from the routing extract. Strings for graph sections, API fields and test fixtures are not OSM keys.

Most value comparisons are exact and case-sensitive. There is no general semicolon parser: the exceptions are described below. “Other values” means values not named in that row, not an inferred OSM default.

## Exact endpoints at the date line (#64)

After the normal import, `osm::Extract::join_seam_endpoints` reconciles a pair
only when the two routable nodes have opposite longitudes of exactly +180 and
-180, identical latitude in OSM integer units, and no third routable node at
that seam latitude. Both nodes must have no tags at all and occur exactly once
in the retained ways, at an end approached from its own side of the seam.
Nearby points, interior nodes, already shared junctions and ambiguous pairs
stay separate.

Only candidate ways' PBF blobs are read again. Their raw `highway`, `name`,
`ref`, `layer`, `level`, `bridge`, `tunnel`, `indoor` and `location` values must
match exactly (missing means empty), and at least one of name/ref must be
nonempty. These checks do not change ordinary routing's layer handling or add
a layer field to the graph. Even missing `layer` versus explicit `layer=0`
is left unjoined: this is a conservative repair, not a proximity join. Node
references and restriction via-node ids use the smaller of the two OSM ids;
way access, direction and turn restrictions remain in force.

## What survives the PBF reader

`osm::routable_ways` accepts ways with at least two nodes, removing consecutive duplicate nodes. With a `highway` key, its value must be in `ROUTABLE` (the highway table below). Without `highway`, the way must satisfy `tags::is_ferry`. A ferry tag does not rescue an unrecognised `highway` value.

`osm::keep_key` retains these exact keys, with any value:

```text
highway route ferry shuttle_train duration name ref oneway junction
access bicycle foot vehicle motor_vehicle motorcar impassable status surface smoothness tracktype
maxspeed source:maxspeed zone:maxspeed lanes segregated bicycle_road
cyclestreet sidewalk footway path crossing bridge bridge:name tunnel covered
layer location lit width maxwidth maxwidth:physical est_width incline service area
sac_scale railway motorroad designation mtb:scale class:bicycle
class:bicycle:touring
```

It also retains every key starting with these prefixes (not just documented suffixes):

```text
cycleway oneway: maxspeed: lanes: bicycle: vehicle: sidewalk: crossing: access: foot:
```

Thus all of `cycleway:left:oneway`, `cycleway:right:separation:left` and even unrecognised `cycleway…` spellings survive. The consumers below decide which matter.

### Read/keep mismatches and retained but unused keys

| Key | Actual result |
|---|---|
| `path=sidewalk`, `path=crossing` | `tags::way_info` and `alleycat_flags` look at `footway`, else `cycleway`, else `path`. `keep_key` kept no `path` until #45, so this third fallback never worked on PBF ways; maps built since keep it. It does not affect `highway=path`. |
| `maxwidth`, `maxwidth:physical` | Both are retained here and read by `tags::max_width_dm`. The earlier missing-key problem is absent in this checkout. |
| `motor_vehicle`, `layer`, `est_width`, `incline` | Retained, but no routing consumer. In particular `motor_vehicle=no` does not itself close a bike route, `est_width` does not supply width, and slope comes from elevation data rather than `incline` (OSM `ele` is not read either). |
| `lanes:*` | Retained, but only total `lanes` is read; directional counts and lane-use strings are unused. |
| `cycleway:*:buffer`, `cycleway:buffer` | Retained by prefix, but no buffer reader. A buffer changes neither kind nor cost. |
| Other retained suffixes | Only the exact keys and separation-key pattern described below are used. Retention alone gives no meaning to `oneway:conditional`, `maxspeed:conditional`, `bicycle:lanes`, `crossing:island`, etc. |

`barrier`, `stop`, `ford`, `type`, `network` and `restriction*` need not be on this list: their consumers read node or relation tags directly. Likewise `leisure`, `landuse`, `amenity`, `shop` and `tourism` go through `areas`, not `keep_key`.

## Access and barriers

`tags::way_info_in` applies country defaults, then `way_info_on` applies date conditions, then `way_info` reads ordinary facts. Ordinary bike access and walking access are separate. A way closed to one traveller can remain for the other. Private service roads can remain for Alleycat. Country-closed roads can remain as traffic a route crosses.

For the tables below:

- Intended access values: `yes`, `designated`, `official`, `permissive`.
- Bike restricted values: `no`, `restricted`, `military`, `emergency`, `private`, `permit`, `agricultural`, `forestry`, `delivery`.
- Foot restricted values: `no`, `restricted`, `military`, `emergency`, `private`, `permit`.

| Keys and values | What Sidewinder does; source | Missing or other values |
|---|---|---|
| `bicycle`, `access` | `tags::bike_way_access` first rejects a bike restricted value in `bicycle`; then permits `bicycle=dismount`; permits `highway=cycleway` unless a bike restricted `access` closes it and `bicycle` has no intended value (#45: GraphHopper lets any cycleway through, which left `access=private` cycleways rideable while classified none); otherwise the first present of `bicycle`, `access` decides if intended/restricted. It uses only the first semicolon item, trimmed. | Allowed on the bike highway list, apart from motorway/motorroad exclusions below. An unrecognised `bicycle` value masks a general `access` restriction. |
| `foot`, `access` | `tags::foot_access` uses the first present key for general permission, splits on semicolons and trims. Any intended value wins; otherwise any foot restricted value denies general permission. A recognised directional foot value can override this for its direction (see Walking). | Foot highway list and sidewalk/motorroad rules decide. |
| `vehicle` | `tags::bike_speed`: any trimmed semicolon item in `no`, `agricultural`, `forestry`, `restricted`, `military`, `emergency`, `private`, `permit` causes 4 km/h pushing unless `bicycle` has an intended value. Also used in ferry access and date precedence. | Ordinary road bike access does not directly test it; speed is unchanged when absent. `delivery` is not a pushing value here. |
| `motorroad=yes` | Bike access refuses it unless an earlier bike/access permission or cycleway/dismount return wins. Foot access refuses it unless intended access or a positive `sidewalk` wins. `tags::bike_way_access`, `foot_access`. | No motorroad exclusion. |
| `service=parking_aisle` | Pushing-section bike priority rules; bike speed capped at 8 km/h unless designated/on a bike network. `tags::bike_priority`, `bike_speed`. | Normal class speed and priority. |
| `service=alley`, `driveway`; `access=private`, `bicycle=private` | `tags::alleycat_flags`: public unrestricted service alleys get the alley flag; private service roads get private; driveways close Alleycat's own access. Non-service `access=no` and inaccessible private roads close it too. `cost::liberties`, `alleycat_own`, `settings` price flags; Alleycat falls back to ordinary bike access where its own rules refuse a usable way. | No special flag. Alleycat can ride eligible footways/pedestrian ways/private service roads and quiet wrong-way streets with separate costs and warnings. Date closures stay closed. |
| Node `barrier` (any nonempty value) | `osm::node_flags` marks a barrier. `fence`, `wall`, `kissing_gate`, `stile`, `turnstile` block bikes by default; only `fence`, `wall` block walkers by default. | Gates, bollards, cycle barriers and other values are passable unless access closes them. No dimensions or gate delays. |
| Node `access=no\|private`, `bicycle=no\|private`, `foot=no\|private` | At a barrier, close the respective mode. Bike `yes\|designated\|permissive\|dismount` overrides a default/general block; foot `yes\|designated\|permissive` does likewise. `osm::node_flags`, `cost::Metric::blocks`, `turn`, `turns_from`. | Access tags on a non-barrier node do not block it. Node `official` is not an overriding permission here. Node conditions are not evaluated. |

`bicycle=use_sidepath` gives bike priority 0.1; `optional_sidepath` gives 0.8 before later priority rules. These discourage the street, rather than forbidding it or linking it to a parallel path. `bicycle=dismount` means 4 km/h, not no bike access. `bicycle=yes|permissive|designated|official` also affects speed/priority as described below. `foot=designated` prefers walking (priority 1.2); `foot=use_sidepath` discourages it (0.3). These are `bike_priority`, `bike_speed`, `foot_priority` rules.

## Highway classes

These are all `osm::ROUTABLE` values. `types::RoadClass::from_highway` stores the class; `_link` stores the base class plus a link bit. Class affects access, speed, priority, turn instructions, traffic and crossing reports.

| `highway` value | Default bike speed before surface, designation and slopes | Default access |
|---|---:|---|
| `motorway`, `motorway_link` | 18 km/h if admitted | Neither bike nor foot by default. Intended access may admit them; a positive `sidewalk` can admit foot. |
| `trunk`, `trunk_link`, `primary`, `primary_link`, `secondary`, `secondary_link`, `tertiary`, `tertiary_link` | 18 | Bike and foot, subject to country rules and access. |
| `residential`, `unclassified`, `service`, `road`, `cycleway` | 18 | Bike and foot; Japan's cycleway foot default differs. |
| `living_street`, `track` | 12 | Bike and foot. |
| `path`, `footway`, `pedestrian`, `platform`, `bridleway` | 6 | Bike (often pushing) and foot; country rules can differ. |
| `steps` | 2 | Bike and foot; walking speed 3 km/h. |
| `corridor` | 4 if admitted | Neither by default: omitted from both access lists. Intended foot access or positive `sidewalk` can admit walking; bike access rejects this class. |

Missing `highway` admits only ferries/shuttle trains. Other values are discarded, including `construction`, `proposed` and `via_ferrata`; `tags::way_info` additionally rejects the first two, and `foot_access` explicitly rejects the last. `construction=*` on an ordinary open highway is not itself a closure.

`tags::bike_priority` combines designation, highway, posted speed, tunnel, sidepath, facility, sharing, tram and bicycle-class rules. GraphHopper credits a `track` on either side to the whole way. Since #45 the stored priority (`tags::stored_bike_priority`) leaves out a track that carries only one direction of travel (by the direction rules below) and sets `INFRA_TRACK_HELD` in the way's `infra`; `cost::bike_priority` gives the direction the track protects GraphHopper's track priority (1.3) back, for every bike model, so the other direction no longer borrows it. Higher precedence wins, not a product of every tag: designation and facility rules at weight 100 generally outrank ordinary class/speed at 40–50. Residential/service/unclassified prefer slightly; primary/trunk and fast roads are discouraged. `cost::calm_streets`, `direct_streets`, `explore_streets` and `settings` add model choices. In Calm (`Params::protected_as_cycleway`, #45), a direction whose kind is protected is priced as a cycleway: its base priority starts from a track's 1.3 (so a lane behind bollards, or an `opposite_track`, prices as the same track drawn separately), with none of its road's busy, moderate or class penalties, no "joining busy traffic" turn cost, crossings of other busy streets priced as from a path; a turn across the road's own traffic still costs. `infra_best()` is also used for the footway factor and Alleycat eligibility.

The designation test is `tags::is_bike_designated`: `bicycle=designated|official`, `segregated=yes`, `bicycle_road=yes`, `cyclestreet=yes`, exact `track` in any main cycleway key, or exact `designated` in **any** of `cycleway:bicycle`, `cycleway:both:bicycle`, `cycleway:left:bicycle`, `cycleway:right:bicycle`. There is no side precedence for this test. Missing/other values do not designate it. Bike-route membership separately acts as designation for speed. These permissions/designations can raise a footway/path's bike speed to 12 km/h (`bicycle=yes`) or 18 (designation/network), subject to surface/smoothness caps; they do not override explicit access restrictions.

For reference, these are the base priority rules before `cost` adds the chosen model. A factor above 1 prefers a way; below 1 discourages it. The largest rule weight wins; later rules replace earlier rules at the same weight.

| Bike priority trigger (`tags::bike_priority`) | Weight and factor |
|---|---|
| No matching preference | 0: 1.0 |
| Designated path, or designated track with tracktype=grade1 / surface=paved, asphalt or concrete | 100: 1.3; other designated ways 1.2 |
| Highway cycleway | 100: 1.3, or 1.2 if intended foot access and not segregated=yes |
| Service/residential/unclassified/cycleway, or known maximum directional speed ≤30 km/h | 40: 1.1 (1.0 in an intended-value tunnel), unless speed ≥71 |
| Motorway/trunk, primary, secondary/bridleway | 50: 0.1 / 0.5 / 0.8; intended-value tunnel worsens by two priority steps, never below 0.1 |
| Other highway at known speed ≥71 km/h (except track) | 50: 0.8, with same tunnel rule |
| Bicycle use_sidepath / optional_sidepath | 100: 0.1 / 0.8, before later cycleway/pushing rules |
| Any main cycleway key=track | 100: 1.3 |
| Any main cycleway key=lane, opposite_track, shared_lane, share_busway or shoulder | 100: improve current priority one step if below 1.2. Opposite_lane, buffered_lane and opposite_share_busway are not in this priority list. |
| Footway/pedestrian/steps/platform/path or service=parking_aisle, when neither of the two preceding cycleway cases applies | 100: 0.9 normally, 0.5 steps, otherwise 1.2 for bicycle=yes/permissive or 1.3 designated. Exact foot=yes without segregated=yes worsens by one step. |
| Railway tram; bicycle class | Tram weight 50: 0.6; class can supply/raise weight 100 as in the surfaces table. |

Priority steps are `0, 0.1, 0.3, 0.5, 0.6, 0.8, 0.9, 1.0, 1.1, 1.2, 1.3, 1.5`. The speed thresholds in these base priority rules require **both** directional speeds to be known; if either is missing, their combined maximum is unknown. Walking base priority similarly uses weights: foot=designated/use_sidepath gives 1.2/0.3 at 100; safe classes or known speed ≤20 give 1.2 at 40; motorway/trunk, primary/secondary and tertiary start their avoid factors at 0.1/0.5/0.8 when no sidewalk is explicit, two steps better otherwise. Other fast streets (>50) use 0.5 with explicit no sidewalk, 0.8 otherwise; explicit no sidewalk alone uses 0.8. An intended-value tunnel changes a safe street to 0.8 without a sidewalk or 1.0 otherwise. Bicycle=official/designated supplies walking 0.9 at weight 44. The foot highway/safe-class lists are in `foot_access` and `foot_priority`.


## Bike facilities and their direction

The cycling rules originate in a client's cycling guide, researched on 2026-10-14. Here they describe `tags::bike_infra_directions`, `side_value`, `side_infra`, `serves`, `separated` as implemented. Kinds are ordered `path > protected > paint > sharrow > none`. A direction takes the best side serving it. `bike_infra` gives the better direction when travel direction is unknown. New graphs store both directions.

### Kinds and sides

`left` and `right` are relative to the way's drawn node order. For **each** side, take `cycleway:<side>`, else `cycleway:both`, else `cycleway`. A present unknown or `no` value stops fallback. No key means none.

| Value of those four keys | Kind |
|---|---|
| `track`, `opposite_track` | Protected |
| `lane`, `opposite_lane`, `buffered_lane` | Paint, upgraded by physical separation or downgraded by pictograms below |
| `shared_lane`, `share_busway`, `opposite_share_busway` | Sharrow |
| `shoulder`, `separate`, `no`, `opposite` | None. Shoulder is not a bike lane; separate is another way; opposite is permission, not infrastructure. |
| `proposed`, `crossing`, `traffic_island`, `link`, `asl`, `yes`, `shared`, any other value | None along the street. `cycleway=crossing` still identifies a crossing way. |

`buffered_lane` is accepted as paint despite being an erroneous older spelling in the wiki. `bicycle_road=yes` or `cyclestreet=yes` supplies at least sharrow in both directions, even when one side has a better facility; other values have no effect. No separate national legal rule for these streets is applied.

### The six direction rules

1. **Explicit direction first.** Look at `cycleway:<side>:oneway`, else `cycleway:both:oneway`, else `cycleway:oneway`: `yes|1|true` serves along; `-1` against; `no` both. These meanings are relative to drawing order in either traffic system. An unknown value masks the fallback keys, then falls through to the ordinary guess.
2. **A single unqualified track on a two-way street serves both directions when no track or painted lane is opposite.** The implementation tests raw resolved values: the opposite side must not be `track`, `opposite_track`, `lane`, `opposite_lane`, `buffered_lane` or (since #45) `separate`, a cycleway drawn as its own way there, which makes one track each side (Copenhagen tags 87 such streets, Berlin 35). `no`, missing, `shared_lane`, `share_busway` and `shoulder` do not prevent this guess. A lane opposite makes it a track one way and paint the other. Tracks on both sides (including plain `cycleway=track`) are two one-way tracks.
3. **An unqualified painted lane on a two-way street serves adjacent traffic.** Right side along and left against in right-hand traffic; **left side along and right against in left-hand traffic**. Rule 2's track-with-lane-opposite case mirrors the same way.
4. **On a one-way street sides normally serve its flow; a lone track on a street open to bikes both ways follows its country's mapping habit (#48).** `oneway=yes|1|true` means along, `-1` against. A roundabout (`junction=roundabout|circular`) with no `oneway` tag counts as `oneway=yes`. When `bike_directions` permits both directions, exactly one side resolves to exact `track`, and that track has no recognised `:oneway`, it carries both directions in `AR BO BR CL CO CR CU DO EC GT HN MX NI PA PE PY SV UY VE` (`TrackHabit::TwoWay`). Everywhere else, the US included, it carries the flow on the near side and contraflow on the far side (`BySide`). The near kerb is the right in right-hand traffic and the left in left-hand traffic, reversed relative to the drawing under `oneway=-1`. The other side must resolve to none of `track`, `opposite_track`, `lane`, `opposite_lane`, `buffered_lane`, `separate`, `opposite`, `share_busway`, `opposite_share_busway`. A missing value, `no`, sharrows or a shoulder does not block the rule. Plain `cycleway=track` and `cycleway:both=track` normally resolve to tracks on both sides and do not qualify. Explicit facility direction still wins. Rule 2 and painted lanes are unchanged.
5. **`opposite_*` reverses an explicit one-way street's flow.** Side does not matter. `oneway=-1` reverses the flow first. Explicit facility direction in rule 1 still wins. On a two-way street these values use the ordinary side rule; only exact `track` receives rule 2.
6. **Take the best usable side for each direction.** An explicitly two-way track and a painted lane opposite yield protected both ways. Sides and best-kind ordering are unchanged in left-hand traffic.

These rules classify facilities. The permissions in the next subsection can disagree with them.

### Why rule 2 is a guess

The wiki's **Key:cycleway:right:oneway** default is with adjacent traffic, including a one-sided track. Rule 2 deliberately differs. The guide's first four-city survey found 9 one-sided tracks explicitly two-way and 168 without direction. Its follow-up across eleven US cities compared direction-tagged OSM tracks with cities' bike-network data:

| One-sided track on a two-way street | OSM with explicit direction | City data matched to unqualified tracks |
|---|---|---|
| Painted lane opposite | 111 one-way, 9 two-way | 31 one-way streets (89 ways), none two-way |
| Nothing or sharrows opposite | 430 two-way, 171 one-way | 27 one-way streets (55 ways), 5 two-way streets (11 ways) |

The lane-opposite evidence agrees: classify a track one way and lane the other. Examples in the research are 14th St NW (Washington), Bayshore Blvd (San Francisco), San Jacinto Blvd (Austin) and E Yesler Way (Seattle). Chouteau Ave reads protected eastbound and paint westbound as mapped in that survey; an explicit track `:oneway=no` would make it protected both ways.

Nothing-opposite evidence is mixed. A city's one-way record may describe a track on each side while OSM maps only one; the guess stays two-way. The research sampled ways every 10 m, matched within 20 m and 30°, required half the samples to match and 60% direction agreement. Alternate distance/angle thresholds changed one way in 291. Caveats remain: clustered samples, 55% of ways shorter than 50 m, older city data, 66 lane-opposite ways without city matches, and explicit OSM direction concentrated in New York/Boston. The direction-bearing city datasets were Washington DDOT Bicycle Lanes, Seattle SDOT Existing Bike Facilities, SFMTA bikeway network, Austin Transportation Bicycle Facilities, NYC DOT Bike Routes and Boston Existing Bike Network (2024). Chicago, Portland and Denver type-only data did not decide direction.

This is evidence for a **US consensus**, not worldwide validation. Sidewinder currently applies rule 2 worldwide, with no country switch to disable it. Mirroring left and right does not resolve whether the guess fits European or other mapping habits. That remains the guide's open question.

### Separately mapped cycleways and bike streets

| Tags | Classification; defaults and limits |
|---|---|
| `highway=cycleway` | Path in both directions unless classification rejects access below. Its actual riding direction is separate. |
| `highway=path\|footway\|pedestrian\|track\|bridleway` plus `bicycle=designated` | Path in both directions under the same access check. `official` does not substitute for `designated` here. |
| `highway=path`, `bicycle=yes` | Also path both ways; this extra branch does not check `access`. |
| For the first two rows: `bicycle=no\|dismount\|private`, or `access=no\|dismount\|private` without `bicycle=yes\|designated\|permissive` | None. Other restriction strings are not checked by this classifier; routing access still has its own rules. |
| `cycleway[:left\|:right\|:both]=separate` | No facility on this street. The separate way stands on its own; no parallel-way match is made for bike access. |
| `segregated=yes` | Does not make a facility physically protected or distinguish path kinds. It does count as bike designation for GraphHopper speed/priority and prevents the shared-foot downgrade. `no`/missing does not. |
| `is_sidepath` | Dropped and unread. No kind or routing effect, regardless of value. |

A one-way cycleway with its own line is called a path, including one beside a street. The separate way's access/direction still governs riding. A bike street supplies sharrows, not a path or protected lane.

### Riding permissions and one-ways

`tags::bike_directions` is the GraphHopper-derived permission reader. `oneway=yes|true|1|-1`, `oneway:bicycle` with those values, restricted `bicycle:forward` / `bicycle:backward`, or restricted `vehicle:forward` / `vehicle:backward` can establish one-way riding. Intended directional bicycle values can excuse the general/vehicle restriction in the code's opposite-direction tests. `junction=roundabout|circular` also implies one-way here.

A one-way is lifted by exact `oneway:bicycle=no`; `opposite`, `opposite_lane`, `opposite_track` or `opposite_share_busway` on `cycleway`, `cycleway:both`, `cycleway:left` or `cycleway:right`; or a lane's own direction against the street's flow, or both ways, in `cycleway:left:oneway`, `cycleway:right:oneway`, `cycleway:both:oneway` or `cycleway:oneway` (`no`; `-1` on a street flowing along its drawing; `yes|1|true` on one flowing against it). For this last test, each side's own direction wins over `both`, then the plain key, as in classification; a side resolved to `no` or `separate` cannot open the road through its `:oneway` tag. The lifted result is both directions, even when another directional restriction was present. Before #45, as in GraphHopper, any `cycleway:both` but `no` lifted it (lanes with the flow on both sides of a one-way included), the `both` and plain `:oneway=no` didn't, `opposite_share_busway` didn't, and a side's `:oneway=-1` reversed the whole street.

Otherwise, if one-way applies, the reverse direction wins if `oneway=-1`, `oneway:bicycle=-1`, restricted `vehicle:forward` or restricted `bicycle:forward` holds. Otherwise only along is rideable. With no one-way restriction, both are rideable. There is no traffic-side swap: these are drawing-order permissions.

The lone-track country habit above applies only after this reader allows riding both ways, including `oneway:bicycle=no` and directional bicycle permissions such as `bicycle:backward=yes|designated` on `oneway=yes`. Inferring a track's direction never opens riding permission. A one-direction track holds its priority for the direction it protects (`INFRA_TRACK_HELD`); a two-way track credits both directions.

`cost::bike_priority` permits **pushing** against an ordinary one-way only where the stored foot direction bit permits walking that way (#55), at half priority, with speed capped at 6 km/h by `bike_speed`; roundabouts forbid it. Bike barriers still block the movement. Up a one-way `highway=cycleway`, into the riders coming down it, the push costs twice as much (since #45): dearer than a footway beside it, so a route takes it only where nothing else reaches. Alleycat can ride qualifying quiet wrong-way streets with a warning/factor, but its own rules exclude wrong-way cycleways and path infrastructure. This is not a promise that every returned bike segment is rideable.

## Separation, buffers and markings

`tags::side_infra` changes **lane-like** values (`lane`, `opposite_lane`, `buffered_lane`), not tracks or shared lanes:

| Key/value | Effect and default |
|---|---|
| `cycleway:<side>:lane=pictogram`, `cycleway:both:lane=pictogram`, `cycleway:lane=pictogram` | Makes sharrow, before protection is considered. The side's own key decides, else `both`, else the plain key (since #45; before, any of them did, so a general pictogram beat a side's `exclusive`). |
| Those lane keys with `advisory`, `exclusive`, `buffered`, `doorzone`, missing or any other value | Remain paint unless physical separation is found. No separate advisory penalty. |
| Any key whose colon-separated components start with `cycleway` and contain exact component `separation` | `tags::separated` uses the second component to choose `left`, `right`, `both`; any other second component means all sides. This includes `cycleway:separation`, `cycleway:<side>:separation`, `…:separation:left\|right`, `…:lane:separation`. Any matching physical value upgrades paint to protected. |
| Physical separation values | `kerb`, `curb`, `separation_kerb`, `bollard`, `flex_post`, `vertical_panel`, `planter`, `jersey_barrier`, `guard_rail`, `fence`, `railing`, `wall`, `hedge`, `structure`, `parking_lane`, `grass_verge`, `tree_row`, `ditch`, `bump`, `greenery`. Semicolon items are trimmed, then tested exactly. |
| Separation `solid_line`, `dashed_line`, `buffer`, `no`, studs or any unlisted value | No physical protection. Missing separation also leaves paint. The side's own keys decide, else `both`'s, else those naming no side (since #45), so a side's `no` cancels a general separator; within one place, keys are ORed. |
| `cycleway:*:buffer` / `cycleway:buffer` (`yes`, `no`, numeric width, anything else) | No dedicated reader; still paint. Buffer width never creates protection. |
| `marking=*`, `traffic_mode=parking`, including cycleway-prefixed variants | Not interpreted. Only `pictogram` in the lane keys and the separation pattern above affect bike-facility kind. `parking_lane` as a separation value does count. |

No separator-specific strength or width changes routing cost. Flex posts and bumps count as protected because that is what the guide calls the facilities cities build, not because the engine certifies that cars cannot cross them.

## Surfaces, smoothness and width

`tags::surface_speed`, `tracktype_speed`, `highway_speed`, `smoothness_factor`, `bike_speed` calculate pre-slope bike speed. Surface and tracktype take the slower recognised value. After designation/highway rules, surface caps the result; smoothness also caps it, with a 2 km/h floor in the ordinary calculation. Missing surface leaves the class speed; a present unrecognised surface forces 4 km/h if no recognised tracktype supplies a speed. `bicycle=dismount`, `railway=platform` or a pushing vehicle restriction also forces 4 km/h.

| `surface` values | Speed ceiling (km/h) |
|---|---:|
| `paved`, `asphalt`, `concrete`, `chipseal` | 18 |
| `concrete:lanes`, `concrete:plates`, `paving_stones`, `paving_stones:30`, `wood` | 16 |
| `compacted`, `fine_gravel`, `pebblestone` | 14 |
| `sett`, `unpaved`, `gravel` | 12 |
| `cobblestone:flattened`, `dirt`, `earth`, `ground`, `metal` | 10 |
| `cobblestone`, `unhewn_cobblestone`, `grass`, `grass_paver`, `clay` | 8 |
| `laterite` | 6 |
| `mud`, `salt`, `sand` | 4 |
| `ice` | 2 |

| Key/values | Effect; missing/other values |
|---|---|
| `tracktype=grade1\|grade2\|grade3\|grade4\|grade5` | 18 / 14 / 12 / 10 / 4 km/h respectively; absent/unknown supplies no cap. `grade1` also identifies a good designated track surface for priority. |
| `smoothness=excellent\|good\|intermediate\|bad\|very_bad\|horrible\|very_horrible\|impassable` | Bike factors 1 / 1 / 0.9 / 0.7 / 0.4 / 0.3 / 0.1 / 0. Missing 1, unknown 0.7. Even impassable is floored at 2 km/h, not excluded. Stored ranks are 1–8, missing 0, unknown 9. Accessible walking prefers ranks 1–2 (×1.8), discourages 4–8 (×0.1); intermediate/unknown/missing neutral. |
| `maxwidth`, else `maxwidth:physical`, else `width` | `tags::max_width_dm` uses the first **present** key, even if invalid, rounded to decimetres. Reads metres, centimetres, feet/inches, common metre spellings and `~`/`approx` at 80%. Invalid/negative/nonfinite or rounded width ≥12.7 m becomes unknown (`NO_WIDTH`); absent also unknown. No fallback after an invalid first key. |
| Invalid width strings | Empty, `default…`, `none`, `unknown`, `unsigned`, `fixme`, `small`, strings containing `unrestricted`/`narrow`, starting `〜`, or containing `; : ( > < - ,` are rejected. |
| `mtb:scale` | Unsigned integer after stripping trailing `+`/`-`, stored as value+1; absent/unparseable 0 (unknown). `cost::bike_priority` and Alleycat reject stored >2 (OSM scale ≥2); walking priority ×0.7 for stored >3 (OSM ≥3). |
| `sac_scale=hiking\|mountain_hiking\|demanding_mountain_hiking\|alpine_hiking\|demanding_alpine_hiking\|difficult_alpine_hiking` | Stored 1–6; other/missing 0. Bike and walking costs exclude ranks ≥2. Rank 1 retains normal walking speed. |
| `class:bicycle:touring`, else `class:bicycle` | Trimmed integers `3,2,1,-1,-2,-3` map to priority `1.5,1.3,1.2,0.8,0.5,0.1`; other/missing neutral 1. `tags::bike_priority` can raise an existing weight-100 priority but does not lower one. |
| `railway=tram` | Bike priority rule 0.6 at weight 50, which higher designation/facility rules can override. Other values do not get this penalty. `railway=platform` forces pushing speed. |

`types::is_rough` separately tests exact `cobblestone`, `unpaved`, `compacted`, `fine_gravel`, `gravel`, `ground`, `dirt`, `grass`, `sand`: route rough-surface reporting, cargo and hill settings, accessible walking. It does not include every slow surface above.

`cost::modifier_factors` discourages tagged width <2 m for cargo bikes (priority ×0.1); `step_free_priority` discourages width <1.5 m (×0.3). Unknown width is neutral, not an assurance of clearance. Node barrier width, kerb height and ramp dimensions are not read. The car-only kerb barrier rule below reads `kerb`, without a height.

### Attached facilities' own facts (#60, 2026-10-18)

For a painted or protected attached facility, each of `surface`, `smoothness` and `width` uses `cycleway:<side>:…`, else `cycleway:both:…`, else `cycleway:…`. A missing fact inherits the road; a present unknown/invalid value uses the same unknown encoding/rule as the road and does not fall through. A facility's width replaces the road's whole `maxwidth` / `maxwidth:physical` / `width` chain. Sharrows, busway sharing, `separate`, and separately drawn paths keep their existing facts.

Only a direction the facility serves gets these values, using the same `serves` and country rules as infrastructure classification. Choose the strongest facility serving that direction; among equals choose the kerb on the rider's traffic side first. An untagged selected facility never borrows another side's facts. Bike speed uses the existing rules with the facility facts substituted, including designation, route networks, tracktype, posted speeds and access. Alleycat's opened riding speeds get the same substitution. Road class, priority and access stay as before. Bikes pushed against a one-way and walking (including step-free and hill settings) keep road facts. Route surface reporting still describes the stored road surface.

The optional `facility_facts` section has one **16-byte** record per affected direction, at most two per way, sorted by `(final way index, against)`: `way: u32`, `surface: u32` (shared string ID, 0 empty), `speed: f32` (km/h), `smoothness: u8`, `max_width: u8` (decimetres, 255 unknown), `against: u8` (0 along, 1 against), `_pad: u8` (zero). It uses `repr(C)` and `Pod`, with no implicit padding. It is remapped after spatial way numbering and included in `SEARCH_SECTIONS`. A missing section means road facts everywhere. The graph format and engine version stay unchanged; map rebuilding enables the change. Nonempty facility sections are fingerprinted in landmark stamps so tables made by a binary that ignores them cannot overestimate the new weights; unstamped legacy tables must be rebuilt for these maps.

### Offline surface audit (#62, 2026-10-18)

The local Missouri PBF and all 40 `data/osm/cities/*.osm.pbf` extracts contain 3,181,938 surface-tagged ways on the reader's routable highway list, with 339 distinct exact surface strings. This counts candidates before access/country filtering, once per way per extract; it is not a worldwide frequency survey. No network or Taginfo query ran. The census reads PBFs without changing them:

```sh
cargo run --offline --release --manifest-path engine/Cargo.toml -p sidewinder-build \
  --example surface_counts -- data/osm/missouri-latest.osm.pbf data/osm/cities/*.osm.pbf
```

Before #62, 313 strings (7,170 candidate ways) were unrecognised. [measurements/surface-audit.csv](surface-audit.csv) lists all of them and their outcome. Two get an existing ceiling: `chipseal` is sealed aggregate pavement (18 km/h, like paved/asphalt); `unhewn_cobblestone` is uncut stone paving (8 km/h, like ordinary cobblestone, without the flattened bonus). The OSM definitions are named **Tag:surface=chipseal** and **Tag:surface=unhewn_cobblestone**; these classifications use their material meanings, not a fresh wiki fetch or a measured cycling speed. No offline wiki page dump was supplied. The numerical ceilings reuse the existing paved/cobblestone classes.

The remaining 311 strings (5,513 candidate ways) stay unknown. Common unresolved values include `woodchips` (588), `tiles` (434), `rock` (430), `stepping_stones` (404), `stone` (402), `concrete:tiles` (388), `bricks` (332), `brick` (296), `metal_grid` (231), `soil` (173), `crushed_limestone` (148), `tartan` (125) and `shells` (119). Without verified definitions or evidence of their rideability, this change does not infer a ceiling for them. Mixed strings such as `concrete;sett` (87) and apparent misspellings remain exact unknown strings too. A future audit can resolve these from supplied wiki definitions; this census alone does not justify doing so.

Unknown surface handling stays at 4 km/h unless a recognised tracktype supplies the existing fallback speed. Smoothness, maxspeed, access, rough-surface reporting and designation priority keep their existing rules. The new surface speeds require a map rebuild.

## Speeds and lanes

| Keys/values | What Sidewinder does; default |
|---|---|
| `maxspeed:forward`, `maxspeed:backward`, `maxspeed` | `tags::maxspeed`: numeric directional value, else numeric general value, else named directional/general value, else named defaults below. Posted numbers take precedence over named defaults. `parse_speed` takes first semicolon item, trimmed. Numeric positive km/h (bare or suffix starting `km`), `mph` and `knots` supported; cap 150 km/h. `walk` = 6. `none` = 150 only for motorway/motorway_link/trunk/trunk_link/primary; otherwise unknown. Invalid/missing remains unknown. |
| `maxspeed:type`, `source:maxspeed`, `zone:maxspeed` | First readable named national code after the above fail. Plain numeric values in these three metadata keys are not parsed as posted speeds. |
| Named speed values | `default_speed` reads `CC:type`, `CC-SUB:type`, `CA:ON:type`, `CC:zoneN`, `CC:zone:N`, `CC:N` (country uppercase/type lowercase). Types: `urban`; `rural\|nsl_single`; `nsl_dual`; `nsl_restricted`; `motorway`; `motorroad`; `express\|expressway`; `living_street`; `pedestrian\|pedestrian_zone`; `bicycle_road\|cyclestreet\|cycle_street`; `school\|school_zone`; `walk`. Looks up subdivision then country in the bundled table; numeric zones use that country's mph/km/h units (km/h if the units lookup fails); unknown named code/type means unknown speed. Numeric zones can therefore parse even for an unknown country code. |
| `lanes` | `tags::lanes` reads initial digits after trimming, unsigned 8-bit and >0. Stored total across both directions. Missing/invalid is 0 (unknown). `lanes:forward\|backward\|both_ways` are used only for the Spanish urban speed rule below; turn-lane tags are unused. |

The complete named-country/type/value data is [default_speeds.tsv](../crates/build/speeds/default_speeds.tsv); [its source note](../crates/build/speeds/README.md) records the wiki's **Default speed limits**, revision 2951812. There is no automatic speed inferred just from the way's country or highway when speed tags are absent.

**Spanish urban codes (#61).** An explicit `ES:urban` in any of the speed keys
above uses the way's layout at build time instead of the table's single 30
km/h row. `highway=living_street` or `pedestrian` supplies the single-platform
proxy: 20 km/h. Otherwise, two or more tagged lanes in the direction means
50 km/h; one lane means 30. An explicit `lanes:forward/backward` wins. Without
it, subtract `lanes:both_ways` from `lanes`; a one-way keeps all remaining lanes,
a two-way subtracts the other direction's tagged count or splits the remainder
equally, rounded down. `oneway=yes/true/1/-1` counts; roundabouts/circular
junctions imply one-way unless explicitly `no/false/0`. Missing, invalid or
ambiguous lane counts retain 30. A three-lane two-way street without a tagged
split therefore stays 30; the rule does not guess which direction has two lanes.
Directional/centre counts must be positive whole numbers. Missing sidewalks,
`sidewalk=no` and absent kerbs do not prove a single-platform street. Numeric
`maxspeed` tags remain authoritative; no code means no inferred Spanish limit.

These 20/30/50 rules implement the RD 970/2020 summary in the #61 brief. Its
exact legal text was not available locally and was not checked. The correction
needs a map rebuild; existing maps keep their stored speeds and answers.

`types::traffic_level` starts motorway/trunk at 4 points, primary 3, secondary 2, tertiary 1, other 0; links count as their class. Total lanes ≥6 add 2, ≥4 add 1. A known speed strictly below 150 km/h, converted to rounded mph, adds 2 at ≥45 mph, 1 at ≥35, subtracts 0.5 at ≤25. At ≥2 points the way is busy, ≥1 moderate, otherwise quiet. Missing speed/lanes adds nothing. `tags::way_info` uses the higher known directional speed for traffic level.

`cost::bike_speed` applies elevation slopes after tagged bike speed; `calm_streets` judges unknown speed/lanes by class, while legacy `reference_calm_streets` and `direct_streets` treat missing speed as infinity and missing lanes as one. Calm prefers quiet bike-route streets and discourages busy streets; speed limits also cap bike speed separately in each direction. No traffic counts, live traffic or lane widths are read.

## Walking: sidewalks, footways, crossings, steps and kerbs

| Keys/values | What Sidewinder does; default |
|---|---|
| `sidewalk`, `sidewalk:both`, `sidewalk:left`, `sidewalk:right` | Resolve each side from its own key, then `sidewalk:both`, then plain `sidewalk` (first present, even if unknown). `yes`/`both`, or the named side (`left`/`right`), means an attached sidewalk; the opposite named side is absent. `separate` means a separately mapped way; `no`/`none` absent; missing/other unknown. At least one attached side admits foot access where a sidewalk can do so and avoids the no-sidewalk penalty. Otherwise any absent/separate side supplies that penalty; two unknown sides keep the untagged priority. General/directional access permissions still take precedence. The same resolution applies to national trunk defaults. Plain-only tags keep their previous access and priority. No side-specific geometry or walking direction is created. |
| `footway=sidewalk`, `cycleway=sidewalk`, `path=sidewalk` | First present of those keys sets a sidewalk-way flag in `way_info`, and participates in Alleycat footway detection. `path` survives the whitelist since #45. These describe the separate way, unlike a road's `sidewalk` key. Other values do not set the flag. On foot, Chill and Explore multiply a flagged way's priority by 1.1 (`sidewalk_factor`), so a walk takes a sidewalk mapped beside a street over the street's roadway (1.4.1). |
| `footway=crossing`, `cycleway=crossing`, `path=crossing` | Same first-present lookup marks a crossing way. `path` survives since #45. Way `crossing=*` independently marks one too. |
| `oneway:foot=yes\|true\|1\|-1` | `foot_access` makes walking one-way; `-1` reverses. General `oneway` with these values also applies on `steps` and `footway`, unless exact `oneway:foot=no`. It does not apply on ordinary roads, paths or pedestrian streets. |
| `foot:forward`, `foot:backward` | Each direction independently recognises the intended and foot restricted values above, with the same trimmed semicolon handling (any intended item wins). A recognised directional value overrides general `foot`, then `access`, and the walking one-way fallback. Without a recognised directional value, general access and the walking one-way rules decide that direction. Both directions can close; an unknown value alone does not make a way one-way. Directional permission can open one direction of `foot=no`. |
| `highway=steps` | Walking 3 km/h before hills; bike 2 km/h; bike priority usually 0.5. Accessible walking/cargo apply ×0.01, so “step-free” is a strong preference rather than a hard steps ban. `cost::foot_speed`, `step_free_priority`, `settings`. |
| `lit` with any value except exact `no` | `way_info` stores a lighting flag; absent/no leaves it unset. No current cost consumer rewards lit streets. It is not a traffic-signal tag. |
| `kerb:height`, `sloped_curb`, `ramp`, `ramp:bicycle`, `ramp:wheelchair`, `step_count`, `handrail`, `wheelchair`, `tactile_paving` | No consumer. Separate keys are dropped; `barrier=kerb` marks a generic passable barrier without a height rule. `kerb` as a bike separation value is used, as above. |

Walking uses `foot_priority`, `foot_speed`, `walk_route_and_crossing_priority`, `walk_area_priority` and the selected Direct/Local/Explore/accessible rules. Default speed is 5 km/h, slopes from elevation. Local/Explore discourage unmarked crossings (priority ×0.4) on crosswalk/path approaches to moderate/busy streets; an explicitly unmarked way also counts. In Sidewinder's Chill and Explore (`quiet_unmarked_crossings`, 1.4.1) an unmarked way counts only over a moderate or busy street, or where it meets no street at either end; over a quiet street it costs what the street beside it does, as an unmarked crossing node there already did. GraphHopper's replicas (`gh-local-walk`, `gh-explore-walk`) keep the ×0.4 on every unmarked way. Walking along a street past crossing nodes is not automatically crossing it. Hiking difficulty, roughness, smoothness and width have the effects above. There is no complete wheelchair-access check.

## Crossings and signals

Node tags go straight to `osm::node_flags`; the way whitelist does not apply.

| Node key/value | Flags and defaults |
|---|---|
| `highway=traffic_signals\|crossing\|stop\|give_way` | Signal, crossing, stop or give-way flag respectively. Other/missing highway supplies none. |
| `stop=all` | All-way-stop flag; useful with `highway=stop`. Other/missing is an ordinary stop. No `direction` or `traffic_signals:direction` reader. |
| `crossing` (any value) | Marks crossing. `traffic_signals` adds signals and marked; `marked\|zebra\|uncontrolled\|pelican\|toucan\|pegasus\|puffin` adds marked. `unmarked\|no` can add unmarked. Other values still identify a crossing. |
| `crossing:signals=yes` | Signal flag, and suppresses the unmarked inference. `no` can help infer an unmarked crossing; other/missing adds no signals. |
| `crossing:markings` (any value except `no`) | Marked flag, suppresses unmarked inference. `no` can help infer unmarked; missing supplies no marking. |
| `railway=crossing\|level_crossing` | Suppresses the unmarked-crossing inference; does not independently set a road-crossing flag or rail delay. |
| `footway=crossing`, `cycleway=crossing` | Evidence for unmarked inference if no crossing value is given. |
| Presence of `barrier`, `highway`, `railway`, `crossing` or `ford` | Enables the GraphHopper-style “kept node tags” guard for unmarked inference. `ford`'s value is not otherwise read; no ford avoidance. |

For that inference, with the guard true and no railway crossing, `crossing=unmarked|no` or an absent/empty crossing value with crossing evidence sets unmarked, unless positive signals/markings suppress it. A bare `highway=crossing` therefore counts as unmarked. This can leave multiple flags on unusual conflicting tags; it is not general validation of a crossing's tags.

Ways use a smaller vocabulary in `tags::way_info`: any `crossing` marks crossing; `traffic_signals` adds signals+marked; `marked|zebra|uncontrolled` marked; `unmarked|no` unmarked. `crossing:signals=yes` adds signals. Way `crossing:markings` is retained but unused, and `pelican|toucan|pegasus|puffin` do not add the way marked flag. Missing crossing tags can still be supplied by `footway|cycleway=crossing`.

`cost::Metric::walk_crossing`, `walk_route_and_crossing_priority`, `bike_crossing`, `turn` and `turns_from` price crossings of moderate/busy streets from connectivity and traffic level. Bikes can use a nearby signal (25 m for Calm/Explore) rather than only the junction's own signal; walking crossing costs use the node's own signal or signals on the incoming/outgoing crossing way. A different arm's signals and nearby nodes do not control that walking movement. `stops_within` can recognise an all-way stop nearby, or an approach stop on a busy street 3–25 m away. `Params::builtin` decides whether/how much those stop flags reduce the price; stored flags alone do not guarantee a discount. Give-way is retained as a node flag but has no dedicated cost.

`crossings` separately reports geometric busy crossings, nearby lights/stops and bridge exemptions. Its ruler is not the turn-pricing algorithm. Bridge/tunnel/area/link flags filter its street candidates, as below.

## Turn restrictions and via-ways

`osm::Relations::read` reads `type=restriction`, preferring `restriction:bicycle` to `restriction` regardless of tag order. It reads `except`, and records presence (not the expression's value) of `restriction:conditional` or `restriction:bicycle:conditional`. Missing/empty restriction normally produces no via-node rule. `from`, `to` and `via` are **member roles**, not tags.

| Keys/values or members | Behaviour |
|---|---|
| `except` with semicolon item `bicycle` (trimmed) | Skip for bikes, even if a bike-specific restriction is present. Other exceptions have no effect. |
| Via **node**, kind starting `no_` or `only_` | [build/src/restrictions.rs](../crates/build/src/restrictions.rs), `Restrictions::prepare`, `resolve`: ban the indicated pair or every other departure. The suffix is not validated; unknown prefixes are skipped. Needs mapped from/to ways each meeting the via node with one incident stretch; missing, disconnected or unsplit ambiguous sides are skipped. |
| Via **ways** | [build/src/via_ways.rs](../crates/build/src/via_ways.rs), `supported`, `Pending::prepare`, `resolve`: supports exactly `no_left_turn`, `no_right_turn`, `no_straight_on`, `no_u_turn`, `only_left_turn`, `only_right_turn`, `only_straight_on`, `only_u_turn`. Builds ordered forbidden sequences, not bans on every visit to the intermediate street. |
| Via-way eligibility | Needs unambiguous from/to/via members, no mixed node+way via, present bike-accessible member ways, unique joins and one simple path through each via way. Missing, non-bike, disconnected, ambiguous and malformed sequences are skipped and counted. |
| Conditional restrictions | Via-way rules with either conditional key are skipped, even alongside an unconditional value. **Via-node rules do not test the conditional marker:** a plain restriction alongside a condition is applied unconditionally; conditional-only relations normally have no kind and are not retained. No time-dependent turn evaluation. |

`cost::Metric::turn` / `turns_from` enforce via-node bans for bikes even when ordinary turn costs are off. [core/src/via_bans.rs](../crates/core/src/via_bans.rs) and the searches enforce via-way sequences. Walking ignores these bike turn restrictions. No `restriction:foot`, conditional-expression or on-red interpretation is supplied. Car-specific restrictions are stored separately as described below. Via-node prefix acceptance may include a `no_*` form the via-way reader deliberately rejects.

## Ferries

`tags::is_ferry`, `ferry_info`, `parse_duration` read ways with no highway:

| Key/values | Behaviour and default |
|---|---|
| `route=ferry` unless `ferry=no`; `route=shuttle_train` unless `shuttle_train=no` | Ferry class for routing. Other/missing route is not a ferry. Marker values other than `no` do not veto it. Ferry **relations** are not expanded into ferry ways. |
| `bicycle`, `foot`, `vehicle`, `access` | Bikes allowed when both bicycle/foot absent, or bicycle has an intended value, provided the first present of bicycle/vehicle/access is not bike-restricted. Walkers allowed when foot absent or intended, provided first foot/access is not foot-restricted. Thus `foot=yes` alone does not admit bikes, while `bicycle=yes` overrides `vehicle=no`; `foot=yes` overrides `access=no`. These comparisons do not split semicolon values. |
| `duration` | Positive minutes (`45`), hours:minutes (`1:30`), hours:minutes:seconds (`1:30:15`, first two seconds characters), or ISO duration with days and H/M/S (`P1DT1H`, `PT1H30M`), including decimal ISO components. Invalid/missing/zero means unknown duration. |
| `name`, `ref` | Trimmed strings for reporting/instructions; missing empty. No bridge-name fallback on ferries. |

`osm::Extract::read_on` stores whole-way length so splitting at junctions does not multiply duration. `cost::ferry_speed` uses whole length/duration, divides speed by 1.4 for waiting, rounds, then clamps to 2–30 km/h bike or 1–15 walking. Unknown/unusable duration uses 1 km/h for <500 m or 6 otherwise, before clamping. Bike base priority is 0.9; foot 1. No schedules, departures, frequency, opening hours, reservation, fares or seasonal ferry operations are read beyond supported access conditions.

## Closures and dates

`conditional::KEYS` are `access:conditional`, `vehicle:conditional`, `bicycle:conditional`, `foot:conditional`; all survive `keep_key`. `override_for` looks most-specific first (bike: bicycle, vehicle, access; foot: foot, access). An active conditional overrides the ordinary value at that level. A more-specific ordinary tag stops the search and beats a less-specific conditional. A present unsupported/inactive condition falls back to ordinary access.

Supported values before `@`: `no`, `yes`, `private`, `restricted`, `military`, `emergency`, `permit`, `agricultural`, `forestry`, `delivery`, `designated`, `official`, `permissive`, `dismount`. For closures, `way_info_on` explicitly removes bike access for the bike restricted list plus `permit`, foot access for the foot restricted list plus `permit`; it prevents Alleycat reopening the bike closure. A conditional key's presence is stored even when no condition could be evaluated.

`conditional::condition` accepts whole dates/ranges at the **map build date**, inclusive: ISO `YYYY-MM-DD`, `YYYY-MM-DD to YYYY-MM-DD` or two full ISO dates joined by `-`; named months `Jan` through `Dec`, month/day and year/month[/day] forms; ranges and semicolon unions; optional enclosing parentheses. Yearless seasons can wrap New Year. Unsupported parts make the entire condition unsupported. Clock times, weekdays, public holidays, weather and date-plus-time expressions are not evaluated. The date does not advance until another map build; this is not departure-time routing.

`highway=construction|proposed` never enters the graph. Ordinary `construction=*`, `proposed=*`, `disused:*`, `abandoned:*`, `opening_date`, `start_date`, `end_date`, `opening_hours` and `seasonal` are not closures read by this code. Node and turn-restriction conditions do not use the whole-day access evaluator.

## Names, refs, bridges and tunnels

| Keys/values | Behaviour; missing/default |
|---|---|
| `name`, `bridge:name` | `tags::street_name` uses trimmed nonempty name, else trimmed bridge:name, else empty. Bridge:name can supply a name even without `bridge=yes`. |
| `ref` | Stored trimmed, else empty. `crossings::name` falls back to ref; [core/src/instructions.rs](../crates/core/src/instructions.rs) uses stored names to describe turns and continuing streets; it does not fall back to ref. No language-specific names or alternate names; car destination tags are stored separately below. |
| `bridge` (any value except exact `no`) | Bridge flag. Missing/no is not a bridge. `crossings` uses it for bridge geometry/exemptions, not a bridge toll or routing multiplier. |
| `tunnel` (any value except exact `no`), or `covered=yes` | Tunnel flag; `walk_route_and_crossing_priority` applies tunnel preferences. The base GraphHopper priorities only test intended tunnel values (`yes\|designated\|official\|permissive`), so an unusual non-no tunnel value sets the flag without that base-priority adjustment. Missing/no/other covered values do not set it. |
| `junction=roundabout\|circular` | Roundabout flag and implied bike one-way; instructions count exits. Other/missing is ordinary junction. No country-side inference of circulation replaces mapped direction. |
| `area=yes` | Area flag; `crossings::street` excludes such ways as traffic-crossing street candidates. It does not turn a plaza polygon into free travel across its interior. Missing/other unset. |
| `layer` | Bridge-name inheritance rejects invalid integers and mismatching values when both path and outline explicitly set one. Missing on either side is unknown. Crossing costs still use bridge/tunnel flags and topology/geometry. |
| `man_made=bridge`, `type=multipolygon`, `name`, `bridge:name` on outlines | The importer separately assembles named closed ways and complete multipolygons. A nameless `bridge=yes` way wholly inside one unambiguous named outline inherits that name. No partial-coverage or adjacent-deck fallback. Holes, boundary contact, missing geometry, ambiguous ring joins, conflicting qualifying names, and continent-sized outlines (over 10,000 0.01-degree grid cells) are rejected. Own name or bridge:name wins. |
| `location=underground\|underwater`, non-`no` `tunnel` | Exclude an unnamed bridge way from outline-name inheritance. No new access or cost effect. |

`areas::path_names` can associate an unnamed separate path with a nearby named street (within 20 m, roughly parallel within 25°), and identify streets it crosses, from graph geometry and stored names. Each path segment and the streets compared with it use one local tangent frame with fixed latitude and longitude; longitude differences and candidate cells wrap at ±180°. Proximity, alignment, sampling and credited length use the same metres. These names and lengths are written by `sidewinder areas`; existing sidecars need rebuilding for the correction in #66. This is reporting context, not an `is_sidepath` or name-tag inference that gives bike access.

## Areas: parks, places and landuse

`map_areas::read_extract` reads the extract itself through `sidewinder-osm` (#205; before, osmium `tags-filter` and `export`, which it reproduces: the same objects, and multipolygons assembled by `sidewinder_osm::area` as osmium's assembler does), so these keys are available independently of `keep_key`. `Areas::from_features` then checks the tags. Relations count only as `type=multipolygon` or `type=boundary`, each member way once; a closed way is an area unless `area=no`, and a line too unless `area=yes`. No missing key creates a park/place; only the following values count.

| Key/values | What counts |
|---|---|
| `leisure=park\|garden\|nature_reserve\|common\|recreation_ground\|dog_park` | Park polygons from ways/relations. |
| `landuse=cemetery\|village_green\|recreation_ground` | Park polygons from ways/relations. Other landuse, including forest/residential/retail, does not itself count. |
| `amenity=grave_yard` | Park; extract filter selects ways (not relations) for this key. |
| `shop` with any value except `vacant` or `no` | Vibrant-place evidence, nodes/ways. |
| `amenity=restaurant\|cafe\|bar\|pub\|fast_food\|ice_cream\|biergarten\|food_court\|marketplace\|library\|theatre\|cinema\|arts_centre\|nightclub` | Vibrant-place evidence, nodes/ways. |
| `tourism=museum\|gallery` | Vibrant-place evidence, nodes/ways. Other tourism does not count. |

Each park polygon needs an outer ring with at least four points and net area ≥2,000 m² (outer minus its holes, in one local metric frame). Holes exclude points only from their own polygon; separate multipolygon members, including islands in holes, still count when they pass the cutoff. Ring winding does not affect area or containment. This corrects #65 when `.areas` is rebuilt. A vibrant cell (0.00125° longitude ×0.001° latitude) needs at least one place itself and eight or more across its 3×3 neighbourhood. Places are deduplicated by the object's type and id (osmium's `@type`/`@id` before #205), so a shop drawn as a closed way counts once, at its line's centre; relations do not count as places. One feature can be both a park and a place. No opening-hours or access filter decides whether a park/place is open to the public.

For opt-in route park names (#122), `sidewinder areas` separately retains polygons
with exact `leisure=park` and a nonblank `name`, with outer rings and holes. The
name is trimmed; no translation or nearby-name inference is used. This optional
`parks` section of `.areas` has no minimum area cutoff and does not affect the
existing flags or costs. Other park-like categories above never supply a park
name. The answer clips its line strictly inside these polygons, excluding holes
and boundary-only travel. Older sidecars have no names and return no spans.

`areas::flags` samples stretches every 10 m: any park/vibrant sample sets that flag. Busy road stretches set busy; other ways within 13 m of a busy road for at least half their samples also count, except crossing ways. This busy layer comes from highway/speed/lanes, not a separate OSM tag. `cost::walk_area_priority` prices park/vibrant/beside-busy, with a separate busy-on-vibrant factor; bike `Metric::compute` uses park/vibrant where the preset asks for them. Missing `.areas` data means no such factors, not that no parks exist.

`place=*`, population, natural features and administrative boundaries in the routing extract are not read for these layers. Country boundaries have their own source below.

## Route networks and country rules

### Route relations

`osm::Relations::read` accepts `type=route` with `route=bicycle`, or walking `route=foot|hiking|walking`. It assigns every way member (roles ignored) a network level. `network` is lowercased: bike `icn|ncn|rcn` and foot `iwn|nwn|rwn` mean international/national/regional (4/3/2); all other values, including `lcn|lwn`, missing and unknown, count local (1). Ways outside such a relation have 0; multiple memberships keep the highest level.

Bike network membership can raise speed as designation, and `cost::bike_priority` multiplies national/international priority by 1.4, local/regional by 1.2. Calm's extra network preference applies only on quiet streets; Explore also uses walking routes. Walking-network membership makes base foot priority neutral (1), rather than the ordinary tag-derived priority. Route names/refs, `state`, `proposed`, `operator`, `colour`, `osmc:symbol`, nested relation membership and other route kinds are not interpreted. Route membership does not create a painted/protected facility or override access.

### Country lookup and defaults

`countries::Countries::find` uses bundled GraphHopper 11.1 country polygons, choosing the smallest overlapping country outline and the supported subdivision inside it. `osm::Extract::read_on` uses each retained way's **middle node**, not a split at every border. Gaps/sea use right-hand traffic and GraphHopper access. Routing-extract `driving_side`, `country`, `addr:country`, `ISO3166-1` and administrative tags are not used. The border file's `properties.id` is a dataset identifier, not a retained way tag.

`countries::LEFT_HAND` has these country/territory codes (everything else defaults right-hand):

```text
AG AI AU BB BD BM BN BS BT BW CC CK CX CY DM FJ FK GB GD GG GY HK ID IE IM IN
IO JE JM JP KE KI KN KY LC LK LS MO MS MT MU MV MW MY MZ NA NF NP NR NU NZ PG
PK PN SB SC SG SH SR SZ TC TH TK TL TO TT TV TZ UG VC VG VI WS ZA ZM ZW
```

The left-hand flag mirrors the adjacent-traffic bike-lane rule and the expensive **across traffic** turn (left in right-hand traffic, right in left-hand traffic: `cost::across_traffic`). It does not reverse way drawing order, explicit `oneway`/`:oneway` values, contraflow relative to flow, or walking directions. Rule 2 and best-side selection are symmetric already. Generic geometric left/right turn costs remain left/right; the across-traffic addition mirrors.

`tags::Implied::new`, `way_info_in` and `rides_footpath` implement these defaults; explicit traveller tags win:

| Country/subdivision | Extra keys/defaults and limits |
|---|---|
| Latin America (`AR BO BR CL CO CR CU DO EC GT HN MX NI PA PE PY SV UY VE`) | A lone undirected track beside a one-way street open to bikes both ways protects both directions (#48, direction rule 4). Elsewhere the track follows its near/far side; US rules remain `Rules::default()`. |
| England and Wales (`GB-ENG`, `GB-WLS`) | `designation=public_footpath` implies bicycle=no (pushing included); `public_bridleway\|restricted_byway\|byway_open_to_all_traffic` implies bicycle=yes only with no `access` tag. Explicit bicycle overrides. Other/missing designation leaves ordinary defaults; Scotland has no designation override. |
| Japan (`JP`) | `highway=cycleway` implies foot=no when `access` absent. Explicit foot overrides. A shared footway with bicycle permission stays shared. |
| Austria, Belgium, Switzerland, Denmark, France, Croatia, Hungary, Slovakia (`AT BE CH DK FR HR HU SK`) | `trunk\|trunk_link` with no `access` defaults closed to bikes unless either side has a recognised bike facility, and closed to foot unless at least one side resolves to an attached sidewalk (side > both > plain, as above). Explicit bicycle/foot overrides each. Facility/sidewalk checks are per traveller, not a complete legal access table. |
| Queensland, ACT, Northern Territory, Tasmania, South Australia, Western Australia (`AU-QLD AU-ACT AU-NT AU-TAS AU-SA AU-WA`) | An unsigned `highway=footway` with no `bicycle`, `access` or `vehicle`, excluding `footway=sidewalk`, gets the speed of bicycle=yes (normally 12 km/h). Priority and Calm's footway factor stay. Sidewalks remain at pushing speed by choice; pedestrian malls/steps are unchanged. NSW/Victoria do not get this adult footpath default. |
| All other countries | GraphHopper access plus correct traffic side. No complete country-by-country bicycle/foot legal model. |

National speed-code parsing is separate: a tagged `DE:urban` can be parsed anywhere, and country lookup does not fill an absent maxspeed. The source comments cite the OSM wiki's per-country access tables; this inventory reports their encoded subset, not an independent legal interpretation.

## Differences from the client's cycling guide

The supplied guide says Sidewinder runs the same classification rules. Most central rules do agree: kinds, side fallback, rule 2's lane-opposite exception, explicit facility direction, physical separation, separately mapped cycleways and bike-street minimum sharrows. These are the differences and limits found on 2026-10-17, and what #45 did about each (Engine; DECISIONS, 2026-10-17). Fixes to the build reach riders with the maps built after them.

| Topic | Guide | Sidewinder code |
|---|---|---|
| Lone track on a one-way open to bikes both ways (#48) | Every side follows the street's flow unless explicitly directed or `opposite_*`. | A lone undirected track carries both directions in the listed Latin American countries. Elsewhere a far-side track carries contraflow, a near-side track the flow. Explicit direction and facilities opposite keep their previous meaning. See MEASUREMENTS, "Lone tracks on one-way streets (#48)". |
| Geography | Rules are US/right-hand; left-hand support is future work and regional habits need review. | Left-hand rules and selected country access defaults are implemented worldwide. Rule 2 is also applied worldwide, without a regional opt-out. **Decided (#48): rule 2 stays worldwide.** Where mappers tag the direction of a lone track on a two-way street, the habit varies by city, not by country: German cities run from 0% one-way (Hannover) to 89% (Berlin), and Germany as a whole is 18%. Explicit tags already win where mappers give them (MEASUREMENTS, "Rule 2 by country (#48)"). Rule 2 now treats `separate` opposite as a track (one each side). |
| Ordinary allowed paths | Separate/designated paths are described as path. | Also `highway=path + bicycle=yes`; this branch ignores general access while classifying. **Intended:** `bicycle=yes` is the more specific permission. Actual access is evaluated separately. |
| Access on a classified path | Rejects bicycle=no/dismount/private, and access=no/private without a bike exception. | First cycleway/designated-path branch also rejects access=dismount, and checks no/private/dismount, not every restricted value: display only. **Fixed:** routing now closes a `highway=cycleway` whose general access is restricted and that no bicycle value opens (0.1–0.5% of cycleways in the cities checked), where it used to let it through as GraphHopper does. |
| A cycleway's own one-way | “A router keeps riders off it the wrong way.” | **Fixed:** walking the bike up a one-way `highway=cycleway` costs twice the ordinary push against a one-way, so it's dearer than a footway beside it and a route goes that way only where nothing else reaches. Refusing it outright left places reachable one way only (2 in Missouri, 7 in Illinois, 19 in Copenhagen). Roundabouts still refuse it. |
| Explicit facility direction versus permission | Explicit lane direction wins in classification; contraflow described as a lane plus bike permission. | **Fixed:** a lane's own `:oneway` (side, `both` or plain) that runs against the street's flow, or both ways, lifts the one-way; it no longer reverses the whole street's riding permission. |
| Old bus-lane contraflow | `opposite_share_busway` described with the other contraflow facilities. | **Fixed:** it lifts one-way riding like `opposite_lane`. |
| Both-side and roundabout defaults | Two-way streets/one-way streets described as coherent facility-and-direction cases. | **Fixed:** `cycleway:both` lifts a one-way only for `opposite_*` values (lanes with the flow on both sides no longer open it the other way), and a roundabout with no `oneway` counts as one-way in `serves`. |
| Buffers and draft markings | Buffers are described as read and still paint; draft parking is explained. | Buffer keys survive but no value is consumed. `marking` and `traffic_mode=parking` are not interpreted. **Intended:** a buffer is still paint, so reading it would change nothing; the draft keys are rare. |
| Side-specific markings | Each side is judged on its applicable tags. | **Fixed:** `pictogram` and separation follow the side, else `both`, else the plain keys, so a side's own value wins. |
| Sidepaths and segregation | Explains is_sidepath, segregated and compulsory sidepaths; places access in the router's remit. | is_sidepath has no reader. segregated=yes changes speed/priority designation but not kind. use_sidepath is a priority discouragement, can be superseded by later facility rules, and never links a street to its separately mapped path. **Intended:** is_sidepath is rare (none in the guide's four cities); the rest is GraphHopper's bike profile. |
| What kind changes | Guide covers the bike layer and kind per direction, not the full routing cost. | **Fixed:** a track's GraphHopper priority goes only to the direction it serves (`INFRA_TRACK_HELD`), and Calm prices a protected direction as a cycleway (`protected_as_cycleway`). Shoulder still improves the base priority while remaining no facility: **intended**, GraphHopper's bike profile counts the room. |

The whitelist's dropped `path` fallback and the walking, restriction, ferry and area rules are broader than the cycling guide's scope. They are documented above, not attributed to that guide. Unknown tagging and contradictory tags need particular care: the code's fallbacks and any-match tests are not a general “explicit beats inferred” policy across all consumers.

## Sources and audit method

This inventory was made without network access: a string search across every `engine/crates/build/src/*.rs` and `engine/crates/core/src/*.rs`, followed through consumers, including the kept-key whitelist, dynamically constructed side keys, included speed table, node/relation readers and osmium filters. Tests helped identify intended edge cases; descriptions above follow executable production branches. These are static code findings, not live-PBF or street validation.

The cycling interpretation and historical research counts come from the client's **OpenStreetMap's cycling tags, and how we read them** and **Is a one-sided cycle track two-way?**, both dated 2026-10-14. This document carries their rules/evidence without depending on their temporary local copies. Those counts are historical, not a fresh survey. No external router comparison has been revalidated here.

Wiki pages named by that guide (read there on 2026-10-14):

- **Key:cycleway**, **Key:cycleway:left**; **Tag:cycleway=lane**, **Tag:cycleway=track**, **Tag:cycleway=shared_lane**, **Tag:cycleway=share_busway**, **Tag:cycleway=separate**, **Tag:cycleway=opposite**, **Tag:cycleway=opposite_lane**, **Tag:cycleway=opposite_track**; **Key:shoulder** (the guide notes no Tag:cycleway=shoulder page).
- **Key:cycleway:right:oneway**, **Key:oneway:bicycle** and **Bicycle** for direction and examples.
- **Key:cycleway:separation**, **Key:separation** (draft), **Key:cycleway:buffer**, **Key:cycleway:lane** for physical separation and paint.
- **Tag:highway=cycleway**, **Key:segregated**, **Key:is_sidepath**, **Key:sidewalk**, **Key:bicycle**, **Key:access** for separate ways/access.
- **Key:bicycle_road**, **Key:cyclestreet** for bike streets.

Code/source comments additionally cite **Default speed limits** (the bundled table's source note above), the OSM wiki's per-country access tables, GraphHopper 11.1's bike/foot access, priority, speed and crossing parsers, FerrySpeedCalculator and OSMReaderUtility.parseDuration. Page names identify the supplied sources; no current wiki wording or legal rule was fetched for this inventory.

## Stored car facts (#91 Step 2)

The car model (`car`, Step 3, below) reads these facts; no rider model does.
The rider rules above are unchanged. `WayInfo` remains 56 bytes; optional `car_ways` has four
bytes per way (forward speed, backward speed, flags, zero padding), remapped
with the spatial way order. A zero speed closes that direction. All stored
speeds are at most 150 km/h. The shared posted-limit parser already caps a
numeric limit at 150 before applying the car's 90% factor; the storage cap is
an additional bound, not a change to that parser.

| Tag read | Car interpretation and default |
|---|---|
| `highway` | Motorway 100, motorway_link 70, trunk 70, trunk_link 65, primary 65, primary_link 60, secondary 60, secondary_link 50, tertiary 50, tertiary_link 40, residential/unclassified 30, living_street 10, service 20, road 20 km/h without a posted limit. Existing Step 1 access decides which ways stay. Tracks/pedestrian streets require explicit opening; busways remain closed to cars. |
| `motorcar`, `motor_vehicle`, `vehicle`, `access` | First present in that order; first semicolon item, trimmed. `yes`, `permissive`, `designated`, `motorcar`, `motor_vehicle`, `vehicle`, `official` open. `private`, `destination`, `delivery`, `customers`, `residents`, `permit`, `unknown` mean ends-only. Other values close. Missing means open on ordinary car highways. On tracks an opening from any of these keys suffices; pedestrian streets require one of the first three. |
| `service` | `emergency_access` closes cars. Parking aisles, parking, alleys, driveways and `drive-through`/`drive-thru` default to 10 km/h; other services to 20. Ends-only driveways are not newly retained for cars. |
| `area`, `impassable`, `status` | `area=yes`, `impassable=yes` or `status=impassable` closes a highway. Missing has no effect. |
| `oneway:motorcar`, `oneway:motor_vehicle`, `oneway:vehicle`, `oneway` | First present in that order. `yes`/`true`/`1` permits forward only, `-1` backward only, `reversible` neither; `no`/`false`/`0`/`alternating` both. Otherwise motorways, motorway links and roundabouts default forward only, other streets both. Bicycle contraflow never changes car directions. |
| `junction` | `roundabout` and `circular` imply one-way unless overridden, as in the existing roundabout parser. Missing has no effect. |
| `motorcar:forward`, `motor_vehicle:forward`, `vehicle:forward`, `access:forward` | First present; the same verdicts as undirected access. Ends-only values keep the speed and set forward ends-only (16); other non-opening values close forward. Missing leaves the one-way result unchanged. Directional access does not reverse a one-way. |
| `motorcar:backward`, `motor_vehicle:backward`, `vehicle:backward`, `access:backward` | Same rule backward, with backward ends-only bit 32. Undirected ends-only bit 1 still applies to both directions. |
| `maxspeed:forward`, `maxspeed:backward`, `maxspeed` | Existing speed parser and named-default precedence documented above; 90% of the selected limit, rounded to integer km/h. Missing/unrecognised limit uses the class speed. |
| `maxspeed:type`, `source:maxspeed`, `zone:maxspeed` | Existing named-default fallback, in that order, when neither directional nor general maxspeed resolves. Missing supplies no limit. Country and urban defaults on otherwise untagged roads are deferred. |
| `maxspeed:advisory` | Parsed numeric speed, used if lower than the posted limit, or alone if no posted limit; then the same 90% factor. Missing/unrecognised leaves the posted/default speed. |
| `surface` | Caps: paving_stones 60, compacted/fine_gravel 50, gravel 40, unpaved/cobblestone/dirt/ground/wood 30, sand/grass 20 km/h. Missing/other values impose no car cap. |
| `tracktype` | For an explicitly opened track: grade1 20, grade2 15, missing/other 10 km/h. |
| `route`, `ferry`, `shuttle_train` | Existing ferry identification. Without a highway, car ferries open when a motorcar/motor_vehicle tag opens them, or when neither foot nor bicycle is present and vehicle/access is missing or open. Other cases close. A ferry flag is stored. |
| `foot`, `bicycle` (ferry) | Presence blocks the implicit car-ferry default unless a motor tag opens it; the values do not grant car access. |
| `duration` | Existing duration parser; speed from the whole ferry way's length / duration, divided by 1.4, rounded and clamped to 2–40 km/h. Missing/invalid duration: 2 below 500 m, otherwise 6 km/h. Splitting a ferry does not multiply its duration. |
| `toll` | Exact `yes` sets the toll flag. Missing/other values do not. |
| `destination`, `destination:ref`, `junction:ref` | Presence on a usable car way sets signed. Sparse `car_signs` stores these strings without trimming; missing is string ID 0. Only these nondirectional sign keys are read. |
| `barrier` (node) | Missing/empty does not block cars. Gates (`gate`, `lift_gate`, `swing_gate`, `sliding_gate`), toll_booth, border_control, cattle_grid, sally_port, no, entrance, height_restrictor and arch pass by default; other values block. |
| `motorcar`, `motor_vehicle`, `vehicle`, `access` (barrier node) | First present in that order, with the same first-semicolon-item verdict as ways. Opening and ends-only values pass; all other values (including `bus` and `no`) block even a gate. With no permission tag, the barrier defaults apply. Rider flags retain their own rules. |
| `bollard` (node) | `rising` makes barrier=bollard pass unless explicitly closed. Missing/other leaves it blocking. |
| `kerb` (node) | `lowered`/`flush` makes barrier=kerb pass unless explicitly closed. Missing/other leaves it blocking. This does not add kerb-height interpretation for riders. |
| `highway=motorway_junction`, `ref`, `name` (node) | `car_exit_points` keeps ref/name (missing = empty) on retained road nodes. Rows are sorted by OSM node ID, 24 bytes each: OSM ID, location, point, ref and name. Point=NONE means a junction location; otherwise location is a stretch and point indexes its stored geometry, including endpoints. Geometry-only nodes remain findable along a route. No new junction is forced: splitting a rider stretch would change its climbs, curvature and answers. |
| `type`, `restriction`, `restriction:vehicle`, `restriction:motor_vehicle`, `restriction:motorcar` (relation) | Only type=restriction. Car kind preference: motorcar, motor_vehicle, vehicle, generic, regardless of tag order. No/only left_turn, right_turn, straight_on and u_turn are supported. Missing/unknown kinds are skipped. Bike kind remains independent, bicycle-specific before generic. |
| `except` (relation) | Semicolon-separated, trimmed motorcar, motor_vehicle or vehicle exempts cars. Bicycle exemptions remain independent. Missing means no exemption. |
| `restriction:conditional`, `restriction:vehicle:conditional`, `restriction:motorcar:conditional`, `restriction:motor_vehicle:conditional` | Conditional-only car rules are skipped and counted, for both via-node and via-way restrictions. When a plain car kind is present it remains enforced; only the conditional part is skipped. No time-dependent evaluation. Bike conditional behavior above is unchanged. |

`N_BLOCKS_CAR` is 4096; `N_CAR_BAN` is 8192 for both pair bans and via-state
transitions. Neither changes the rider junction mask. Bits 16384 and 32768
remain free. Car node/via rules retain the bike resolver's conservative
geometric disambiguation: malformed, missing, disconnected or ambiguous
members are counted rather than guessed. Car node pairs, via sequences and
automaton departures must also permit travel in every stored direction. Car-only relations do not enter bike bans.

`car_ends` is sorted sparse `[stretch, area]`, with IDs starting at 1. It joins
ends-only stretches and the public pieces they enclose. First, take undirected
components of every car-open stretch, including ends-only ones; within each,
the largest public piece by stretches is its own main network (ties use the
lowest stretch index). Other public pieces in that component that touch
ends-only roads join their area. A public component of its own is never
enclosed. Car-blocking nodes separate components. A public piece can join
several private pieces into one area. A direction-specific ends-only flag on
an open direction also puts its stretch in this area table; Step 3 must check
the direction flags as well as area membership, leaving the unrestricted
direction public. Enclosed public stretches have the area's ends-only rule.

`car_islands` is a separate bitset, one bit per stretch. Iterative strong
components include usable car directions, barriers, node bans and expanded
via-way states, including ends-only roads. Each component counts distinct
physical stretches; fewer than 200 is small. A stretch is marked only when
none of its directions/states belongs to a large component. Legal U-turns join
directions. At a car-blocking node only the reverse direction (`de ^ 1`)
is considered, subject to its speed and turn bans: a blocked dead end allows
turning back, without permitting passage. The rider snap section and magic
are unchanged. Car facts, flags and strings are excluded from landmark stamps; weights and engine versions
are unchanged. A rebuild adds the facts to each region.

## The car model (#91 Step 3)

No new tag is read: the car model (`Params::builtin("car")`, `cost::Metric::compute_car` and `car_turn`, [core/src/car.rs](../crates/core/src/car.rs)) prices what the build already stores. The CLI and the planning functions reach it; the HTTP API doesn't offer it until Step 5.

| Fact | How a drive reads it |
|---|---|
| `car_ways` speeds | A stretch's time is its length at its stored speed each way; 0 closes that direction. The straight-line bound of lazy weights assumes 150 km/h, the storage cap. Ferries' stored speeds are already their own. |
| `car_ways` ends-only flags (1, 16, 32) and `car_ends` | An ends-only direction (flag 1, or 16 forward / 32 backward) is used only in the ends-only area the drive starts or ends in. A direction-specific flag leaves the other direction public. Enclosed public pieces are in their area's rows and stay public themselves. The check is the drive's own, per search; the shared weights keep ends-only directions usable, so landmarks treat them as usable (a relaxation). An end that public roads shut in (under 1,000 directions reachable, or reaching it, without meeting the other end: a public one-way into a lot whose exits are private) may also use the areas bounding it (`car::Ends::of`). |
| `highway=traffic_signals` (node flag) | 8 s, once per junction: not again where the stretch just driven is under 40 m and starts at a light (divided roads map one per carriageway). Ramp meters carry no light flag (above), so they cost nothing. |
| `highway=stop`, `stop=all` (node flags) | 2 s, without a direction: the flag applies to every way through the node. Not added where a light is. |
| `highway=give_way` (node flag) | 1 s, without a direction; not where a light or stop is. |
| Junction shape, `junction=roundabout`, `W3_LEFT_HAND` | OSRM's turn delay (up to 7.5 s, bias 1.075, mirrored where traffic drives on the left) where three or more car roads meet, plus up to 2 s across oncoming traffic except on roundabouts; a U-turn 20 s. |
| `N_BLOCKS_CAR` | Closes the junction except for turning back there, as car islands are built. |
| `car_turn_bans`, `car_via_*`, `N_CAR_BAN` | Bind drives; the bike's bans don't, and the car's don't bind riders. |
| Snapping | A drive starts and ends on a street a car may use: trunks yes; motorways, their ramps, tunnels and ferries no; never a stretch in `car_islands` (the next street is tried). Ends-only streets are fine. |

## Private streets for riders (#92, #91 Step 9)

A street whose only bar to a mode is `private` access is ends-only for that
mode: a ride or walk may use it only in the ends-only area its start or its
destination is in (a waypoint is an end of both its legs), and Alleycat
anywhere. The way as kept stays today's (`W3_CLOSED`, no `W_BIKE`/`W_FOOT`,
zero priorities, unknown sides), so an older binary sees today's network;
the opened facts sit beside it. Code: `tags::rider_way_in`, `osm::node_flags`,
`build/src/rider_network.rs`, `core/src/rider_ends.rs`.

| Tag | What it does |
|---|---|
| `access`, `bicycle` = exactly `private` (way) | When that is the deciding value of the bike's chain (`bike_way_access`: `bicycle`, then `access`), the street is ends-only by bike. Lifting it means reading it as neither a restriction nor a permission, so the chain falls through to its defaults: `bicycle=no` still closes it, and a motorway stays closed. |
| `access`, `foot` = exactly `private` (way) | The same for walkers' chain (`foot_access`: `foot`, then `access`). `foot=no` keeps it closed on foot. |
| `highway` (way) | Only streets: `residential`, `unclassified`, `living_street`, `road`, `tertiary`, `secondary`, `primary` and their links. Private `service` roads stay Alleycat's only, as before; driveways and tracks stay out; footways and paths aren't opened. The way must already be in the map (the car keeps private streets), so no stretch is added or split. |
| `*:conditional` (way) | A dated closure in force on the build's date keeps the street closed to that mode. |
| `access=destination`, `customers`, `residents` | Open to riders before, and left exactly so: no new restriction on anything a rider used. |
| Directional private (`bicycle:forward=private`, `vehicle:backward=private`), `private;...` lists | Not lifted: they stay closed, as before. |
| `barrier=*` with `access`, `bicycle` or `foot` = `private` (node) | Where the barrier blocks a mode only because it's private (with `private` lifted, it would pass), it gets `N_PRIVATE_BIKE` (16384) or `N_PRIVATE_FOOT` (32768) beside `N_BLOCKS_BIKE`/`N_BLOCKS_FOOT`. A fence, a stile, `bicycle=no` or a kissing gate (bikes) still blocks. Older binaries ignore both bits. |

What the build stores (optional sections; names of 16 bytes at most):

| Section | Shape | What |
|---|---|---|
| `rider_ways` | 16 bytes a street, sorted by way | The modes it's ends-only for (`RIDER_BIKE` 1, `RIDER_FOOT` 2) and the opened facts: bike directions and priority, Alleycat's `W3_PRIVATE` and one-way bits, foot directions and priority. |
| `bike_ends`, `foot_ends` | `[stretch, area]`, sorted, areas from 1 | Each mode's ends-only areas: connected pieces of its ends-only stretches, joined at junctions and at private gates (for that mode), plus the public pieces they enclose. A public piece is enclosed when it isn't the largest public piece of its part of the opened network and meets an ends-only stretch or a private gate: a cul-de-sac behind a gate, a public loop inside an estate. Hard barriers join nothing. |
| `rider_end_bits` | a bit a stretch, bikes' then walkers' | Ends-only for the mode: the search's fast check. |
| `rider_islands` | a bit a stretch, bikes' then walkers' | Islands of the mode's opened network: components (joined as `snap::islands` joins them, a private gate passing only where it leads into an area) that hold no stretch today's network calls a non-island. Private streets that reach none of today's main streets are islands however many. Used for stretches in an area; every other stretch keeps today's island bit. |
| meta `rider_ends: true` | | The map carries all of the above; every read-time change is gated by it (and by its landmarks, below). |

How they're read, on a map marked `rider_ends` whose `.alt` was worked out
on the opened network (`landmarks::Loaded::rider_ends`; otherwise today's
rules, logged):

- **A route's points** (`/v1/route`, `/v1/snap`, the CLI's `route` and `bench`)
  snap with every private street open: a point inside a gate snaps to its
  street. A route's heads-ups (`avoid`) match private streets too.
  Detours, reach, isochrones, loops, sketches and annotate keep today's
  network.
- **A leg** whose start or destination stretch is in an area (or any
  Alleycat leg) gets a view of the metric that admits those areas
  (`rider_ends::View`). Its ends-only stretches get their opened weight
  where the search reads a weight (`Metric::weight`, `seconds`), never in
  the shared cache. A private gate passes a movement into or out of an
  admitted area. A leg with neither end in an area gets no view, so it is
  searched as before (its landmarks apart: on legs over 25 km the inflated
  search can find another line within its allowance).
- **A bike's view** of a private street that's ends-only on foot as well
  carries the opened foot facts, so a bike walks a private one-way the
  wrong way as it would a public one; with `foot=no` it doesn't.
- **A private gate across a through street** (a public street on both sides,
  joined some other way) has no area and stays closed to every trip.
- **Alleycat** goes through any area, and any private gate into one. On a
  stretch in an area its leg doesn't start or end in it lists liberty
  `private` (a private street, or a public street behind private gates)
  and pays `alleycat_private` for it, whichever it is. In its leg's own
  areas it rides as any route there does: no liberty, no extra price. It
  rides private streets at their riding speed either way (the liberty
  doesn't decide it). The cached bound a metre takes the least of every
  way a view can price a stretch in an area.
- **Turns** at and onto private streets are priced from the way's stored
  level, as any street's. Turn restrictions naming a private street stay
  out of the bike's bans, as before (an `only_*` from a public street would
  bind riders who never enter).
- **Walking sides** on private streets are unknown (no invented sidewalk
  facts); `infra` and crossings come from the stored way, unchanged.
- **Landmarks** for rider models and Calm's tiles are worked out on the
  opened network (`View::everywhere`), marked `rider_ends: {"rules": 1}` in
  the `.alt` index beside the stamp, which is unchanged.
