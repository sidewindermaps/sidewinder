"""Make default_speeds.tsv from osm-legal-default-speeds' legal_default_speeds.json.

    python3 -I engine/crates/build/speeds/make_table.py legal_default_speeds.json

One row per country (or subdivision) and named road type: code, road type,
maxspeed as tagged ("50", "60 mph", "walk"). Only the plain maxspeed is kept;
the per-vehicle and conditional limits aren't for bikes or walkers. The
nameless entry (a country's other roads) is "other".
"""

import json
import os
import sys

src = json.load(open(sys.argv[1]))
out = os.path.join(os.path.dirname(os.path.abspath(__file__)), "default_speeds.tsv")
rows = []
for code, entries in sorted(src["speedLimitsByCountryCode"].items()):
    seen = set()
    for e in entries:
        name = e.get("name") or "other"
        speed = e.get("tags", {}).get("maxspeed")
        if not speed or name in seen:
            continue
        seen.add(name)
        rows.append(f"{code}\t{name}\t{speed}")
meta = src["meta"]
with open(out, "w") as f:
    f.write(f"# From {meta['source']} (revision {meta['revisionId']}, {meta['timestamp']}), via osm-legal-default-speeds; see README.md\n")
    f.write("\n".join(rows) + "\n")
print(f"{len(rows)} rows -> {out}")
