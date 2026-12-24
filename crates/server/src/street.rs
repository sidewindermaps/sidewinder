//! The street choice: every endpoint that plans on streets takes `mode`, `profile`, `preferences` and `modifiers`,
//! checked and resolved here into the model it routes on. Each request is
//! read strictly: an unknown field is refused, naming it.

use super::*;
use serde::de::DeserializeOwned;
use sidewinder_core::preferences::{self, Preferences, Resolved};

/// The endpoints that take a street choice.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Endpoint {
    Route,
    Compare,
    Tradeoffs,
    Snap,
    Loop,
    Sketch,
    Detours,
    Matrix,
    Annotate,
    Isochrone,
    Corridors,
    Prepare,
    Transit,
}

impl Endpoint {
    /// The request's name, for messages and the log.
    pub fn name(self) -> &'static str {
        match self {
            Endpoint::Route => "route",
            Endpoint::Compare => "compare",
            Endpoint::Tradeoffs => "tradeoffs",
            Endpoint::Snap => "snap",
            Endpoint::Loop => "loop",
            Endpoint::Sketch => "sketch",
            Endpoint::Detours => "detours",
            Endpoint::Matrix => "matrix",
            Endpoint::Annotate => "annotate",
            Endpoint::Isochrone => "isochrone",
            Endpoint::Corridors => "corridors",
            Endpoint::Prepare => "prepare",
            Endpoint::Transit => "transit",
        }
    }

    /// The mode when a request names none: a bike, or a walk to transit.
    fn default_mode(self) -> &'static str {
        if self == Endpoint::Transit { "walk" } else { "bike" }
    }

    /// The profile when a request names none (a loop explores; corridors use direct so
    /// commercial boulevards aren't shadowed behind low-cost quiet detours).
    fn default_profile(self, mode: &str) -> &'static str {
        match (self, mode) {
            (_, "car") => "fastest",
            (Endpoint::Loop, _) => "explore",
            (Endpoint::Corridors, _) => "direct",
            (_, "walk") => "chill",
            _ => "safer",
        }
    }

    /// Whether drives are planned here (for keys whose plan drives).
    fn drives(self) -> bool {
        matches!(
            self,
            Endpoint::Route
                | Endpoint::Compare
                | Endpoint::Tradeoffs
                | Endpoint::Snap
                | Endpoint::Matrix
                | Endpoint::Isochrone
                | Endpoint::Detours
                | Endpoint::Prepare
        )
    }

    /// Whether custom `.char` channel weights (`character`) are accepted here.
    fn takes_character(self) -> bool {
        matches!(
            self,
            Endpoint::Route | Endpoint::Loop | Endpoint::Tradeoffs | Endpoint::Compare | Endpoint::Corridors | Endpoint::Prepare
        )
    }
}

/// A request with a street choice: its own fields, read by serde (strictly:
/// `deny_unknown_fields`), and the model the choice resolves to.
pub trait Request: DeserializeOwned {
    const ENDPOINT: Endpoint;
    fn resolved(&mut self, street: Resolved);
    fn set_explicit_profile(&mut self, _explicit: bool) {}
}

/// A request's street choice, once read: `street::read` sets it.
pub fn of(street: &Option<Resolved>) -> &Resolved {
    street.as_ref().expect("a request read by street::read")
}

/// A request body read and its street choice resolved, or the problem with
/// it, in a rider's words.
pub fn read<B: Request>(body: Value) -> Result<B, Problem> {
    read_tuned(body, None)
}

/// `read`, with a bench server's fixed walking parameters (never over HTTP).
pub(crate) fn read_tuned<B: Request>(body: Value, walk: Option<&HashMap<String, Params>>) -> Result<B, Problem> {
    let Value::Object(mut v) = body else {
        return Err(Problem::bad("Couldn't read that request: it isn't a JSON object."));
    };
    let explicit_profile = v.contains_key("profile");
    let street = choice(&mut v, B::ENDPOINT, walk)?;
    let mut b: B = fields(Value::Object(v), B::ENDPOINT.name())?;
    b.resolved(street);
    b.set_explicit_profile(explicit_profile);
    Ok(b)
}

/// The rest of a request, read strictly: an unknown field named in a rider's
/// words (a preference or modifier sent on its own is told where it goes).
pub(crate) fn fields<B: DeserializeOwned>(v: Value, request: &str) -> Result<B, Problem> {
    let mut top = Vec::new();
    if let Value::Object(o) = &v {
        top = o.keys().cloned().collect();
        if matches!(request, "route" | "compare" | "tradeoffs") {
            for key in ["steps", "crossings"] {
                if o.get(key).is_some_and(Value::is_number) {
                    if request == "tradeoffs" {
                        return Err(Problem::bad(format!("{key} is true or false.")));
                    }
                    return Err(Problem::bad(format!(
                        "{key} is true or false; to send the {key} preference, put it in preferences, like {{\"preferences\": {{\"{key}\": 2}}}}."
                    )));
                }
            }
        }
    }
    serde_json::from_value(v).map_err(|e| unreadable_field(&e.to_string(), request, &top))
}

/// Sanitizes a caller-supplied field name before echoing it in a 400 error:
/// keeps only printable ASCII (`0x20..=0x7E`), caps at 64 characters (with
/// `"..."` when truncated), and substitutes `"<invalid>"` if nothing remains.
pub(crate) fn sanitize_field(name: &str) -> String {
    const MAX_LEN: usize = 64;
    let mut out = String::new();
    let mut truncated = false;
    for ch in name.chars() {
        if !ch.is_ascii_graphic() && ch != ' ' {
            continue;
        }
        if out.len() >= MAX_LEN {
            truncated = true;
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "<invalid>".to_string()
    } else {
        if truncated {
            out.push_str("...");
        }
        out
    }
}

/// serde's error as a message: an unknown field at the top of the request
/// (`top`, its keys) by its name; one inside a heads-up or a waypoint as
/// serde says it.
pub(crate) fn unreadable_field(e: &str, request: &str, top: &[String]) -> Problem {
    if let Some(rest) = e.strip_prefix("unknown field `")
        && let Some(name) = rest.split('`').next()
        && top.iter().any(|k| k == name)
    {
        if request != "tradeoffs" && preferences::is_name(name) {
            return Problem::bad(format!(
                "{name} is a preference: send it in preferences, like {{\"preferences\": {{\"{name}\": 2}}}}."
            ));
        }
        if matches!(name, "newRider" | "cargo" | "stepFree" | "avoidTolls" | "avoidFerries") {
            return Problem::bad(format!(
                "{name} is a modifier: send it in modifiers, like {{\"modifiers\": {{\"{name}\": true}}}}."
            ));
        }
        let a = if request.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
        return Problem::bad(format!("There's no field called {} in {a} {request} request.", sanitize_field(name)));
    }
    Problem::bad(format!("Couldn't read that request: {e}"))
}

/// `profile` sent as a mode: the one old name with words of its own, as the
/// mistake is otherwise baffling.
const TRAP: &str = "profile is the kind of route (safer, direct, explore, scofflaw, chill, fastest, or blank) and mode is bike, walk or car.";

/// Takes `mode`, `profile`, `preferences` and `modifiers` out of a request
/// and resolves them.
pub fn choice(v: &mut serde_json::Map<String, Value>, endpoint: Endpoint, walk: Option<&HashMap<String, Params>>) -> Result<Resolved, Problem> {
    let mode = match v.remove("mode") {
        None => endpoint.default_mode().to_string(),
        Some(Value::String(m)) => m,
        Some(_) => return Err(Problem::bad("mode is bike, walk or car.")),
    };
    let profile = match v.remove("profile") {
        None => None,
        Some(Value::String(p)) => Some(p),
        Some(_) => return Err(Problem::bad("profile is a built-in profile's id, or blank.")),
    };
    if let Some(m) = match profile.as_deref() {
        Some("bike") => Some("bike"),
        Some("walk" | "foot") => Some("walk"),
        Some("car") => Some("car"),
        _ => None,
    } {
        return Err(Problem::bad(format!("{TRAP} Send mode: \"{m}\".")));
    }
    if mode == "car" && !endpoint.drives() {
        return Err(Problem::bad(format!("There's no car mode for {}.", endpoint.name())));
    }
    if endpoint == Endpoint::Transit && !matches!(mode.as_str(), "walk" | "bike") {
        return Err(Problem::bad("A transit trip's mode is walk or bike."));
    }
    let modifiers = modifiers(v.remove("modifiers"))?;
    let raw_character = if endpoint.takes_character() { v.remove("character") } else { None };
    let budget_profile = if endpoint == Endpoint::Route && profile.is_none() && v.get("budget").is_some_and(Value::is_object) {
        Some(
            v.get("budget")
                .and_then(|b| b.get("relativeTo"))
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| {
                    preferences::Mode::from_name(&mode)
                        .map(sidewinder_core::tradeoffs::Objective::default_baseline_profile)
                        .unwrap_or_else(|| endpoint.default_profile(&mode))
                        .to_string()
                }),
        )
    } else {
        None
    };
    let profile = profile.or(budget_profile).unwrap_or_else(|| endpoint.default_profile(&mode).to_string());
    let mut resolved = resolve(&mode, &profile, v.remove("preferences"), modifiers, endpoint, walk)?;
    if let Some(raw_char) = raw_character
        && !raw_char.is_null()
    {
        let entries = parse_character(Some(raw_char), false)?;
        resolved.apply_custom_character(entries).map_err(Problem::bad)?;
    }
    Ok(resolved)
}

/// Parses and validates an optional `character` object mapping custom `.char`
/// channel names to multipliers in `0.2..=5.0` (snapped to the 32 preference
/// log steps). Rejects built-in channel names (directing callers to
/// `preferences`), invalid channel names, and out-of-range values.
pub(crate) fn parse_character(raw: Option<Value>, reject_null: bool) -> Result<Vec<(String, i32)>, Problem> {
    let object = match raw {
        None => return Ok(Vec::new()),
        Some(Value::Null) if !reject_null => return Ok(Vec::new()),
        Some(Value::Object(o)) => o,
        Some(_) => {
            return Err(Problem::bad("character is an object mapping custom channel names to numbers from 0.2 to 5."));
        }
    };
    let mut entries: Vec<(String, i32)> = Vec::with_capacity(object.len());
    for (key, value) in object {
        let canonical = preferences::current_name(&key);
        if sidewinder_core::graph::builtin_channel_index(canonical).is_some() {
            return Err(Problem::bad(format!(
                "{} is a built-in preference: send it in preferences, like {{\"preferences\": {{\"{canonical}\": 2}}}}.",
                sanitize_field(&key)
            )));
        }
        if let Err(msg) = sidewinder_core::graph::validate_channel_name(&key) {
            return Err(Problem::bad(format!("Invalid character channel {}: {msg}.", sanitize_field(&key))));
        }
        let step = value
            .as_f64()
            .and_then(preferences::step_of)
            .ok_or_else(|| Problem::bad(format!("character.{} must be a number from 0.2 to 5.", sanitize_field(&key))))?;
        entries.push((key, step));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

/// Validates an optional `at` local wall-clock timestamp (`YYYY-MM-DDTHH:MM[:SS]`
/// without UTC `Z` or timezone offset), refusing car mode, and returns quantized
/// 15-minute time-of-day weights `[morning, day, evening, late]` for `.char`
/// `tod_periods` modulation.
pub(crate) fn parse_at_param(at: Option<&str>, is_car: bool) -> Result<Option<[f32; 4]>, Problem> {
    let Some(raw) = at else {
        return Ok(None);
    };
    if is_car {
        return Err(Problem::bad("at is for trips by bike and on foot."));
    }
    crate::place_source::validate_open_at(raw).map_err(|msg| Problem::bad(msg.replacen("openAt", "at", 1)))?;
    let hour: u8 = raw[11..13].parse().expect("validated hour");
    let minute: u8 = raw[14..16].parse().expect("validated minute");
    Ok(Some(sidewinder_core::cost::tod_weights_for_local_time_quantized(hour, minute)))
}

/// Applies optional quantized time-of-day weights onto `p` ONLY when `p` uses
/// an urban (non-waterfront) street-character channel and at least one
/// consulted map carries `.char` `tod_periods`. Non-character profiles, pure
/// `waterfront` profiles, and maps without `tod_periods` stay untouched so
/// prebuilt `.tt` turn tables and permanent metric caches stay hot.
pub(crate) fn apply_tod_weights_for_maps(p: &mut Params, tw: Option<[f32; 4]>, maps: &[&Map]) {
    if let Some(w) = tw
        && p.uses_urban_character()
        && maps.iter().any(|m| m.g.has_tod())
    {
        p.char_tod_weights = Some(w);
        p.custom = true;
    }
}

/// Verifies that every requested custom `.char` channel exists in the loaded
/// `.char` sidecar of every map in `maps`.
pub(crate) fn validate_character_on_maps(custom_char: &[(String, i32)], maps: &[&Map]) -> Result<(), Problem> {
    if custom_char.is_empty() {
        return Ok(());
    }
    for &map in maps {
        if !map.g.has_character() {
            return Err(Problem::bad(format!(
                "Custom character channels require a street-character sidecar (.char), which isn't loaded for region {}.",
                map.region
            )));
        }
        for (name, _) in custom_char {
            if map.g.char_channel_slot(name).is_none() {
                return Err(Problem::bad(format!(
                    "Unknown custom character channel {} for region {}.",
                    sanitize_field(name),
                    map.region
                )));
            }
        }
    }
    Ok(())
}

/// One mode's profile and preferences, with the request's modifiers (a
/// journey's `walk` and `bike` too).
pub(crate) fn resolve(
    mode: &str,
    profile: &str,
    raw_preferences: Option<Value>,
    modifiers: preferences::Modifiers,
    endpoint: Endpoint,
    walk: Option<&HashMap<String, Params>>,
) -> Result<Resolved, Problem> {
    // A modifier for another mode would do nothing: refuse it.
    modifiers.validate(mode).map_err(Problem::bad)?;
    let (mode, start, base) = preferences::start(mode, Some(profile)).map_err(Problem::bad)?;
    let pref_mode = preferences::Mode::from_name(mode).expect("start returns a known mode");
    let prefs = match &raw_preferences {
        None | Some(Value::Null) => Preferences::none(pref_mode),
        Some(p) => Preferences::from_value(pref_mode, p).map_err(Problem::bad)?,
    };
    resolve_parsed(mode, start, base, prefs, modifiers, endpoint, walk)
}

/// Resolves an already-parsed `Preferences` + `Modifiers` against a profile
/// template, applying `walk_tuning` when configured.
pub(crate) fn resolve_with_preferences(
    mode: &str,
    profile: &str,
    prefs: Preferences,
    modifiers: preferences::Modifiers,
    endpoint: Endpoint,
    walk: Option<&HashMap<String, Params>>,
) -> Result<Resolved, Problem> {
    modifiers.validate(mode).map_err(Problem::bad)?;
    let (mode, start, base) = preferences::start(mode, Some(profile)).map_err(Problem::bad)?;
    resolve_parsed(mode, start, base, prefs, modifiers, endpoint, walk)
}

fn resolve_parsed(
    mode: &'static str,
    start: &'static str,
    mut base: Params,
    prefs: Preferences,
    modifiers: preferences::Modifiers,
    endpoint: Endpoint,
    walk: Option<&HashMap<String, Params>>,
) -> Result<Resolved, Problem> {
    if start == "scofflaw" && matches!(endpoint, Endpoint::Loop | Endpoint::Sketch) {
        return Err(Problem::bad(format!(
            "{} can be safer, direct, explore or blank.",
            if endpoint == Endpoint::Loop { "Loops" } else { "Sketches" }
        )));
    }
    if mode == "walk"
        && start != "blank"
        && let Some(changes) = walk
    {
        walk_tuning::apply(&mut base, start, changes);
    }
    preferences::finish(mode, start, &base, prefs, modifiers).map_err(Problem::bad)
}

/// The modifiers: newRider, cargo, stepFree, avoidTolls and avoidFerries, each true or false.
pub(crate) fn modifiers(v: Option<Value>) -> Result<preferences::Modifiers, Problem> {
    let mut out = preferences::Modifiers::default();
    let object = match v {
        None | Some(Value::Null) => return Ok(out),
        Some(Value::Object(o)) => o,
        Some(_) => return Err(Problem::bad("modifiers is an object, like {\"newRider\": true}.")),
    };
    for (key, value) in object {
        let flag = match key.as_str() {
            "newRider" => &mut out.new_rider,
            "cargo" => &mut out.cargo,
            "stepFree" => &mut out.step_free,
            "avoidTolls" => &mut out.avoid_tolls,
            "avoidFerries" => &mut out.avoid_ferries,
            other => {
                return Err(Problem::bad(format!(
                    "There's no modifier called {}: newRider, cargo, stepFree, avoidTolls or avoidFerries.",
                    sanitize_field(other)
                )));
            }
        };
        *flag = value.as_bool().ok_or_else(|| Problem::bad(format!("The modifier {key} is true or false.")))?;
    }
    Ok(out)
}

/// A model by the new names, for tests: mode, profile, preferences, modifiers.
#[cfg(test)]
pub(crate) fn model(mode: &str, profile: &str, preferences: Value, modifiers: Value) -> Params {
    let modifiers = self::modifiers(Some(modifiers)).unwrap();
    resolve(mode, profile, Some(preferences), modifiers, Endpoint::Route, None).unwrap().params
}

/// What the log says of a request: only fixed words, never the request's.
pub(crate) fn log_line(endpoint: &str, street: &Resolved, count: usize) -> String {
    let custom = if street.params.custom { " custom" } else { "" };
    format!("{endpoint} {}/{}{custom} {count} items", street.mode, street.start)
}

/// The worst of several maps' estimates is the highest: `own` is best,
/// `none` (no bound, none coming) worst.
pub(crate) fn estimate_rank(e: &str) -> usize {
    ["own", "shared", "preparing", "none"].iter().position(|x| *x == e).unwrap_or(3)
}

/// The echo of a street choice: its start, the preferences as used, the id,
/// and how long legs were bounded on `regions`' maps (the worst of them).
pub(crate) fn echo(app: &App, street: &Resolved, regions: &[String]) -> Value {
    echo_for_params(app, street, &street.params, regions)
}

/// As [`echo`], evaluating `profile.estimate` against the effective `Params`
/// actually searched (including request-scoped `sides` or `char_tod_weights`).
pub(crate) fn echo_for_params(app: &App, street: &Resolved, effective: &Params, regions: &[String]) -> Value {
    let estimate = app
        .maps
        .iter()
        .filter(|m| regions.iter().any(|r| r == &m.region))
        .map(|m| m.estimate_of(effective))
        .max_by_key(|e| estimate_rank(e))
        .unwrap_or("none");
    let mut profile = street.echo();
    profile["estimate"] = json!(estimate);
    profile
}

/// The regions an answer's `meta.maps` names.
pub(crate) fn regions(out: &Value) -> Vec<String> {
    out["meta"]["maps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["region"].as_str().map(String::from))
        .collect()
}

/// An answer with its `profile`.
pub(crate) fn with_profile(app: &App, mut out: Value, street: &Resolved) -> Value {
    out["profile"] = echo(app, street, &regions(&out));
    out
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sanitize_tests {
    use super::*;

    #[test]
    fn sanitize_field_truncates_and_strips_control_chars() {
        assert_eq!(sanitize_field("bogus"), "bogus");
        let exact = "a".repeat(64);
        assert_eq!(sanitize_field(&exact), exact);
        let huge = "x".repeat(200);
        assert_eq!(sanitize_field(&huge), format!("{}...", "x".repeat(64)));
        assert_eq!(sanitize_field("bad\r\n\x1b[31mfield\0"), "bad[31mfield");
        assert_eq!(sanitize_field("\r\n\t\0"), "<invalid>");
        assert_eq!(sanitize_field(""), "<invalid>");

        let err = unreadable_field(&format!("unknown field `{huge}`, expected ..."), "route", std::slice::from_ref(&huge));
        assert!(err.message.len() < 160, "{}", err.message);
        assert!(err.message.contains(&format!("{}...", "x".repeat(64))));

        let err = modifiers(Some(json!({ "foo\r\nbar": true }))).unwrap_err();
        assert!(!err.message.contains('\r') && !err.message.contains('\n'), "{}", err.message);
        assert!(err.message.contains("foobar"), "{}", err.message);
    }
}
