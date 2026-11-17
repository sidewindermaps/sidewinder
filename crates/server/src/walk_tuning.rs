//! Fixed, local-only walk settings for the bench. No per-request model cache.
use anyhow::{Result, ensure};
use serde_json::Value;
use sidewinder_core::cost::Params;
use std::collections::HashMap;

pub(super) fn check_host(host: &str) -> Result<()> {
    ensure!(
        host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()),
        "--walk-params requires a loopback IP (127.0.0.1 or ::1)"
    );
    Ok(())
}

pub(super) fn parse(value: &Value) -> Result<HashMap<String, Params>> {
    let models = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("walk parameters must be an object keyed by model"))?;
    let mut out = HashMap::new();
    for (name, changes) in models {
        ensure!(
            matches!(name.as_str(), "walk-local" | "walk-direct" | "walk-explore"),
            "no walking model called {name}"
        );
        let fields = changes.as_object().ok_or_else(|| anyhow::anyhow!("{name} parameters must be an object"))?;
        for (key, value) in fields {
            // The vibrant factors by either name (stored tuning files say lively_*).
            let factor = matches!(
                key.as_str(),
                "beside_busy_factor" | "vibrant_busy_factor" | "lively_busy_factor" | "park_factor" | "vibrant_factor" | "lively_factor"
            );
            ensure!(
                factor || matches!(key.as_str(), "cross_busy" | "distance_influence"),
                "{key} is not a walk tuning parameter"
            );
            let n = value.as_f64().unwrap_or(f64::NAN) as f32;
            ensure!(
                n.is_finite() && if factor { n > 0.0 } else { n >= 0.0 },
                "{key} must be finite and {}",
                if factor { "positive" } else { "nonnegative" }
            );
        }
        let mut p = Params::builtin(name, Some(&changes.to_string()))?;
        p.cross_moderate = p.cross_busy / 3.0;
        out.insert(name.clone(), p);
    }
    Ok(out)
}

/// `profile` is the walk's built-in id: chill, direct or explore.
pub(super) fn apply(p: &mut Params, profile: &str, changes: &HashMap<String, Params>) {
    let name = match profile {
        "chill" => "walk-local",
        "direct" => "walk-direct",
        _ => "walk-explore",
    };
    if let Some(tuned) = changes.get(name) {
        p.beside_busy_factor = tuned.beside_busy_factor;
        p.vibrant_busy_factor = tuned.vibrant_busy_factor;
        p.park_factor = tuned.park_factor;
        p.vibrant_factor = tuned.vibrant_factor;
        p.distance_influence = tuned.distance_influence;
        p.cross_busy = tuned.cross_busy;
        p.cross_moderate = tuned.cross_moderate;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_fixed_finite_walk_parameters_are_accepted() {
        for value in [
            json!([]),
            json!({"calm": {}}),
            json!({"walk-local": {"foot": false}}),
            json!({"walk-local": {"park_factor": 0}}),
            json!({"walk-local": {"cross_busy": -1}}),
            json!({"walk-local": {"vibrant_factor": 1e100}}),
        ] {
            assert!(parse(&value).is_err(), "{value}");
        }
        let changes = parse(&json!({"walk-local": {"cross_busy": 150, "beside_busy_factor": 0.2}})).unwrap();
        let mut p = Params::builtin("walk-chill", None).unwrap();
        (p.step_free, p.hills) = (true, "avoid".into());
        apply(&mut p, "chill", &changes);
        assert_eq!((p.cross_busy, p.cross_moderate), (150.0, 50.0));
        assert_eq!(p.beside_busy_factor, 0.2);
        assert!(p.step_free);
        assert_eq!(p.hills, "avoid");
    }

    #[test]
    fn tuning_cannot_bind_an_external_interface() {
        for host in ["0.0.0.0", "::", "192.168.1.1", "example.com", "localhost.example.com"] {
            assert!(check_host(host).is_err());
        }
        for host in ["127.0.0.1", "::1"] {
            assert!(check_host(host).is_ok());
        }
    }
}
