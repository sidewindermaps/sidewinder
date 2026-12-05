# National default speeds

When an OpenStreetMap way carries a named speed code such as `maxspeed=DE:urban`,
`maxspeed=GB:nsl_single`, `maxspeed:type=CA:ON:urban`, or `zone:maxspeed=DE:30`,
`sidewinder-build` resolves it through `tags::default_speed`. Ways with no speed
tags stay unknown.

## Built-in statutory defaults

`crates/build/src/tags.rs` carries a compact built-in table of statutory
national road speed limits (urban, rural, dual carriageway, motorroad, motorway,
living street, pedestrian zone, bicycle road, school zone, and km/h vs. mph
units) covering major countries and subdivisions, plus Spain's RD 970/2020
urban layout rule for `ES:urban`.

## Runtime TSV override

To supply additional subdivisions or override the built-in statutory defaults at
build time, pass `--default-speeds <path.tsv>` to `sidewinder build`:

```
# CODE<TAB>KIND<TAB>SPEED
DE	urban	50
DE	rural	100
DE	motorway	none
GB	urban	30 mph
GB	rural	60 mph
GB	dual carriageway	70 mph
BE-VLG	rural	70
```

Blank lines and lines starting with `#` are ignored. `CODE` is an ISO 3166-1
country code or ISO 3166-2 subdivision code (case-insensitive); `KIND` is the
road category (`urban`, `rural`, `other`, `dual carriageway`, `motorroad`,
`expressway`, `motorway`, `living street`, `pedestrian zone`, `cycle street`,
`school zone`, or the matching underscore form); `SPEED` is any value accepted
by `tags::parse_speed` (for example `50`, `60 mph`, `walk`, or `none`). Entries
in the TSV file take precedence over the built-in table.
