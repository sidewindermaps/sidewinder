# National default speeds built into sidewinder-build

## default_speeds.tsv

The speed a country's code stands for, so a road tagged `maxspeed=DE:rural`, `GB:nsl_single` or `CA:ON:urban` reads as fast as it is (`default_speed` in `src/tags.rs`, #26). A road with no speed at all stays unknown, as before.

- **From:** the OpenStreetMap wiki's [Default speed limits](https://wiki.openstreetmap.org/wiki/Default_speed_limits) page, revision 2951812 (2026-02-04), as compiled by [osm-legal-default-speeds](https://github.com/westnordost/osm-legal-default-speeds) into `demo/distribution/legal_default_speeds.json` (SHA-256 `52942db4f1bdac9454e3c7663363d078104d7c6549de16edcc97c79c62a2f2d9`, fetched 2026-10-15), which GraphHopper also uses.
- **What it is:** a row per country or subdivision (`BE-VLG`, `CA-ON`, `US-MO`) and named road type (`urban`, `rural`, `motorway`, `living street`, `cycle street`; `other` for a country's remaining roads), with the plain `maxspeed` as the wiki gives it. Per-vehicle and conditional limits are left out: they aren't for bikes or walkers.
- **Licence:** the wiki's content is under Creative Commons Attribution-ShareAlike 2.0 (https://wiki.openstreetmap.org/wiki/Wiki_content_license), © OpenStreetMap wiki contributors. osm-legal-default-speeds' own code is BSD-3-Clause; none of it is used here, only its compiled table.
- **Making it again:** `python3 -I engine/crates/build/speeds/make_table.py legal_default_speeds.json`.

The codes read: `CC:type` or `CC-SUB:type` (`DE:urban`, `BE-VLG:rural`), Canada's `CA:ON:urban`, a zone's number (`DE:zone30`, `DE:zone:30`, `DE:30`), and Britain's `nsl_single`, `nsl_dual` and `nsl_restricted`. They're read from `maxspeed`, and where that has no speed, from `maxspeed:type`, `source:maxspeed` or `zone:maxspeed`. A code the table doesn't have reads as no speed.

The selected table keeps its [CC BY-SA 2.0](https://creativecommons.org/licenses/by-sa/2.0/)
terms, apart from the code around it. `tags.rs` embeds it in the executable, so a
copy of the binary carries the table, its credit and the licence's address (the
engine's NOTICE). Whether a table of legal speed limits is protected expression at
all, or only facts, is left open; it's credited and licensed as if it were.
