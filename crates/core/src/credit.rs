//! Prepared map-answer attribution items for OpenStreetMap (ODbL-1.0) and
//! Copernicus DEM (GLO-30 and GLO-90, distributed under the official ESA
//! Copernicus DEM licence).
use serde_json::{Value, json};
use std::sync::LazyLock;

pub const OSM_CREDIT: &str = "© OpenStreetMap contributors";
// Required attribution text under the ESA Copernicus DEM licence (GLO-30 then GLO-90).
pub const COPERNICUS_NOTICE: &str = "Elevation data produced using Copernicus WorldDEM-30 © DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved. Elevation data produced using Copernicus WorldDEM™-90 © DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved. The organisations in charge of the Copernicus programme by law or by delegation do not incur any liability for any use of the Copernicus WorldDEM-30. The organisations in charge of the Copernicus programme by law or by delegation do not incur any liability for any use of the Copernicus WorldDEM™-90.";

pub static MAP: LazyLock<Value> = LazyLock::new(|| {
    json!([{
        "source": "osm", "credit": OSM_CREDIT, "licence": "ODbL-1.0",
        "url": "https://www.openstreetmap.org/copyright",
        "licenceUrl": "https://opendatacommons.org/licenses/odbl/1-0/"
    }])
});

pub static ELEVATION: LazyLock<Value> = LazyLock::new(|| {
    let mut items = MAP.as_array().unwrap().clone();
    items.push(json!({
        "source": "copernicus-dem", "credit": "Elevation: Copernicus DEM",
        "licence": "Copernicus-DEM",
        "url": "https://dataspace.copernicus.eu/explore-data/data-collections/copernicus-contributing-missions/collections-description/COP-DEM",
        "notice": COPERNICUS_NOTICE
    }));
    Value::Array(items)
});

/// Prepare both lists when the server loads; requests only clone values.
pub fn prepare() {
    LazyLock::force(&MAP);
    LazyLock::force(&ELEVATION);
}

/// Where a licence's own text is, by the `licence` an item carries: an SPDX
/// id, or a transit ledger's `kind` where it names one licence and version.
/// None for the rest (`agency-terms`, `cc-by` without its version, a
/// national licence): the item's `url` says where to read those.
pub fn licence_url(licence: &str) -> Option<&'static str> {
    Some(match licence {
        "ODbL-1.0" | "odbl" => "https://opendatacommons.org/licenses/odbl/1-0/",
        "CC0-1.0" | "cc0" => "https://creativecommons.org/publicdomain/zero/1.0/",
        "CC-BY-4.0" => "https://creativecommons.org/licenses/by/4.0/",
        "CC-BY-SA-4.0" => "https://creativecommons.org/licenses/by-sa/4.0/",
        "CDLA-Permissive-2.0" => "https://cdla.dev/permissive-2-0/",
        "Apache-2.0" => "https://www.apache.org/licenses/LICENSE-2.0",
        _ => return None,
    })
}

/// One credit in the shape every answer's `attribution` uses (docs/API.md,
/// "Every answer"): `source`, `credit` and `licence`, then `url`,
/// `licenceUrl`, `notice` and `updatedAt` where there are any, and a
/// module's own fields (transit's `feed`). Optional fields that are null or
/// empty are left out, and `licenceUrl` comes from `licence_url` unless the
/// item brings its own. None without a source, credit or licence.
pub fn item(v: &Value) -> Option<Value> {
    let o = v.as_object()?;
    let text = |k: &str| o.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let (source, credit, licence) = (text("source")?, text("credit")?, text("licence")?);
    let mut out = json!({"source": source, "credit": credit, "licence": licence});
    for (k, v) in o {
        if matches!(k.as_str(), "source" | "credit" | "licence") || v.is_null() || v.as_str() == Some("") {
            continue;
        }
        out[k] = v.clone();
    }
    if out.get("licenceUrl").is_none()
        && let Some(url) = licence_url(licence)
    {
        out["licenceUrl"] = json!(url);
    }
    Some(out)
}

/// Adds credits to a list, each once: an item merges only with one equal
/// in every field, so no words or dates are lost.
pub fn merge<'a>(into: &mut Vec<Value>, items: impl IntoIterator<Item = &'a Value>) {
    for c in items {
        if !into.contains(c) {
            into.push(c.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_items_are_in_the_one_shape() {
        for c in ELEVATION.as_array().unwrap() {
            assert_eq!(item(c).as_ref(), Some(c), "{c}");
        }
    }

    #[test]
    fn an_item_drops_empty_fields_and_finds_its_licence() {
        let c =
            item(&json!({"source": "transit:x", "feed": "x", "credit": "X", "licence": "cc0", "url": null, "notice": "", "updatedAt": "2026-11-13T00:00:00Z"}))
                .unwrap();
        assert_eq!(
            c,
            json!({"source": "transit:x", "feed": "x", "credit": "X", "licence": "cc0", "updatedAt": "2026-11-13T00:00:00Z",
                   "licenceUrl": "https://creativecommons.org/publicdomain/zero/1.0/"})
        );
        // A licence without a table entry has none; one the item brings stays.
        assert!(
            item(&json!({"source": "s", "credit": "c", "licence": "agency-terms"}))
                .unwrap()
                .get("licenceUrl")
                .is_none()
        );
        let own = json!({"source": "s", "credit": "c", "licence": "odbl", "licenceUrl": "https://example.org/l"});
        assert_eq!(item(&own).unwrap()["licenceUrl"], "https://example.org/l");
        for missing in ["source", "credit", "licence"] {
            let mut v = json!({"source": "s", "credit": "c", "licence": "l"});
            v[missing] = json!("");
            assert_eq!(item(&v), None, "{missing}");
        }
    }

    #[test]
    fn merge_keeps_items_that_differ_in_any_field() {
        let mut list = MAP.as_array().unwrap().clone();
        let mut dated = MAP[0].clone();
        dated["updatedAt"] = json!("2026-11-13T00:00:00Z");
        merge(&mut list, ELEVATION.as_array().unwrap().iter().chain([&dated]));
        assert_eq!(list.len(), 3);
        assert_eq!(list[1]["source"], "copernicus-dem");
    }
}
