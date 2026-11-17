//! Local experiments; neither server requests nor production defaults use these options.
//! dense_search --graph G --trips T --model calm --method tight --alt A --out O
//! dense_search --graph G --build geographic --count 32 --out A
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sidewinder_core::{
    cost::{Metric, Params},
    graph, landmarks,
    search::{Search, bidirectional::Bidirectional},
    snap::Snapper,
};
use std::{collections::BTreeMap, path::Path, time::Instant};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut opt = BTreeMap::new();
    while let Some(key) = args.next() {
        let value = args.next().with_context(|| format!("no value for {key}"))?;
        opt.insert(key, value);
    }
    let get = |key: &str| opt.get(key).map(String::as_str);
    let g = graph::load(Path::new(get("--graph").context("--graph required")?))?;
    let out = Path::new(get("--out").context("--out required")?);
    if let Some(selection) = get("--build") {
        let selection = match selection {
            "geographic" => landmarks::Selection::Geographic,
            "farthest" => landmarks::Selection::Farthest,
            "coverage" => landmarks::Selection::Coverage,
            _ => bail!("unknown selection"),
        };
        let count: usize = get("--count").unwrap_or("16").parse()?;
        let mut writer = landmarks::Builder::new(out, 4)?;
        let start = Instant::now();
        for model in ["safer", "direct", "explore", "scofflaw"] {
            let t = Instant::now();
            let m = Metric::cached(&g, Params::builtin(model, None)?);
            let n = writer.add_selected(&g, &m, count, selection)?;
            eprintln!("{model}: {n} landmarks {:.3}s", t.elapsed().as_secs_f64());
        }
        let bytes = writer.finish()?;
        eprintln!("total {:.3}s, {bytes} bytes", start.elapsed().as_secs_f64());
        return Ok(());
    }
    let model = get("--model").unwrap_or("safer");
    let t = Instant::now();
    let p = Params::builtin(model, get("--params"))?;
    let mut m = Metric::cached(&g, p);
    if let Some(path) = get("--alt") {
        m = m.with_landmarks(&landmarks::load(Path::new(path), &g)?);
        if m.alt.is_none() {
            bail!("no matching landmarks for {model}");
        }
    }
    let metric_ms = t.elapsed().as_secs_f64() * 1000.0;
    let compare = get("--reference-alt")
        .map(|path| {
            if path == "none" {
                Ok(Vec::new())
            } else {
                landmarks::load(Path::new(path), &g)
            }
        })
        .transpose()?;
    let candidate = m.alt.clone();
    let reference = compare.as_ref().and_then(|sets| landmarks::pick(sets, &m.p));
    if get("--reference-alt").is_some_and(|p| p != "none") && reference.is_none() {
        bail!("no matching reference landmarks for {model}");
    }
    let trips: BTreeMap<String, Vec<[f64; 2]>> = serde_json::from_str(&std::fs::read_to_string(get("--trips").context("--trips required")?)?)?;
    let repeat: usize = get("--repeat").unwrap_or("5").parse()?;
    let active: usize = get("--active").unwrap_or("4").parse()?;
    let method = get("--method").unwrap_or("reference");
    let snapper = Snapper::new(&g);
    let mut forward = Search::new(&g);
    let mut backward = Bidirectional::new(&g);
    let mut results = BTreeMap::<String, Value>::new();
    for (name, pts) in trips {
        let src = snapper.snap(&g, &m, pts[0], 500.0).context("start not near")?;
        let dst = snapper.snap(&g, &m, *pts.last().context("empty trip")?, 500.0).context("finish not near")?;
        let mut times = Vec::new();
        let mut reference_times = Vec::new();
        let mut reference_last = None;
        let mut last = None;
        for i in 0..repeat.max(1) + usize::from(compare.is_some()) {
            for is_reference in if i % 2 == 0 { [true, false] } else { [false, true] } {
                if is_reference && compare.is_none() {
                    continue;
                }
                m.alt = if is_reference { reference.clone() } else { candidate.clone() };
                let t = Instant::now();
                let found = match if is_reference { "reference" } else { method } {
                    "reference" => forward.route(&g, &m, &src, &dst),
                    "tight" => forward.route_tight(&g, &m, &src, &dst, active),
                    "bidirectional" => backward.route(&g, &m, &src, &dst, active),
                    _ => bail!("unknown method {method}"),
                };
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                if is_reference {
                    reference_last = found;
                } else {
                    last = found;
                }
                if i > 0 || compare.is_none() {
                    if is_reference {
                        reference_times.push(ms);
                    } else {
                        times.push(ms);
                    }
                }
            }
        }
        let mut sorted = times.clone();
        sorted.sort_by(f64::total_cmp);
        let bytes = if method == "bidirectional" { backward.bytes() } else { forward.bytes() };
        results.insert(name.clone(), match last {
            Some(r) => json!({"ms":sorted[sorted.len()/2], "samples_ms":times, "weight":r.weight,
                "settled":r.settled, "state_bytes":bytes, "directions":r.des, "same_edge":r.same_edge}),
            None => json!({"error":"no route", "gave_up":if method=="bidirectional" {backward.gave_up} else {forward.gave_up}, "samples_ms":times, "state_bytes":bytes}),
        });
        if compare.is_some() {
            let mut sorted = reference_times.clone();
            sorted.sort_by(f64::total_cmp);
            results.get_mut(&name).unwrap()["reference"] = match reference_last {
                Some(r) => json!({"ms":sorted[sorted.len()/2],"samples_ms":reference_times,"weight":r.weight,"settled":r.settled}),
                None => json!({"error":"no route"}),
            };
        }
        eprintln!("{name}: {:.2} ms, {} settled", sorted[sorted.len() / 2], results[&name]["settled"]);
    }
    std::fs::write(
        out,
        serde_json::to_vec(&json!({"model":model, "method":method, "active":active, "metric_ms":metric_ms, "trips":results}))?,
    )?;
    Ok(())
}
