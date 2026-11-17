//! Offline #67/#63 bench. Build this example against both revisions; alternate
//! processes with `bench/search_ab.py`. No sockets or shared-map writes.
//! search_bench GRAPH timing|memory [REQUESTS=300]
use anyhow::{Context, Result, ensure};
use serde_json::json;
use sidewinder_core::{
    cost::{Metric, Params},
    graph,
    search::{Search, Tree},
    snap::Snapper,
};
use std::{path::Path, time::Instant};

// Lets the identical harness build on the old revision (which had no trim).
#[allow(dead_code)]
trait OldWorkspace {
    fn trim(&mut self) {}
}
impl OldWorkspace for Search {}
impl OldWorkspace for Tree {}

#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn rss() -> Result<u64> {
    unsafe {
        let mut info: libc::mach_task_basic_info = std::mem::zeroed();
        let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
        ensure!(
            libc::task_info(
                libc::mach_task_self(),
                libc::MACH_TASK_BASIC_INFO,
                (&mut info as *mut libc::mach_task_basic_info).cast(),
                &mut count
            ) == 0,
            "task_info failed"
        );
        Ok(info.resident_size)
    }
}
#[cfg(target_os = "linux")]
fn rss() -> Result<u64> {
    let stat = std::fs::read_to_string("/proc/self/statm")?;
    Ok(stat.split_whitespace().nth(1).context("resident pages")?.parse::<u64>()? * unsafe { libc::sysconf(libc::_SC_PAGESIZE) as u64 })
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let g = graph::load(Path::new(args.get(1).context("graph")?))?;
    let m = Metric::cached(&g, Params::builtin("safer", None)?);
    let snapper = Snapper::new(&g);
    let snap = |p| snapper.snap(&g, &m, p, 1000.0).context("snap");
    let mut search = Search::new(&g);
    let mut fwd = Tree::new(&g);
    let mut bwd = Tree::new(&g);
    let src = snap([-90.2555, 38.6075])?;
    let dst = snap([-90.2076, 38.6272])?;
    if args.get(2).is_some_and(|v| v == "memory") {
        let mut samples = Vec::new();
        let mut record = |stage: &str, search: &Search, fwd: &Tree| -> Result<()> {
            samples.push(json!({"stage":stage,"rss_bytes":rss()?,"search_bytes":search.bytes(),"tree_bytes":fwd.bytes()}));
            Ok(())
        };
        record("initial", &search, &fwd)?;
        let far = snap([-95.4595, 40.3544])?;
        let long_src = snap([-90.0556, 36.2362])?;
        let found = search.route(&g, &m, &long_src, &far);
        let route_settled = search.settled;
        let route_found = found.is_some();
        record("long_route", &search, &fwd)?;
        search.trim();
        record("route_returned", &search, &fwd)?;
        for _ in 0..100 {
            search.route(&g, &m, &src, &dst);
            search.trim();
        }
        record("100_short_routes", &search, &fwd)?;
        fwd.forward_time(&g, &m, &src, 86_400.0);
        fwd.result().map_err(|e| anyhow::anyhow!("long tree {e:?}"))?;
        let tree_settled = fwd.settled;
        record("long_tree", &search, &fwd)?;
        fwd.trim();
        record("tree_returned", &search, &fwd)?;
        for _ in 0..100 {
            fwd.forward_time(&g, &m, &src, 900.0);
            fwd.trim();
        }
        record("100_short_trees", &search, &fwd)?;
        println!(
            "{}",
            json!({"route_found":route_found,"route_settled":route_settled,"tree_settled":tree_settled,"samples":samples})
        );
        return Ok(());
    }
    let targets: Vec<_> = (0..200)
        .filter_map(|i| snap([-90.36 + f64::from(i % 20) * 0.175 / 19.0, 38.52 + f64::from(i / 20) * 0.24 / 9.0]).ok())
        .collect();
    ensure!(targets.len() >= 150, "too few targets");
    let requests: usize = args.get(3).map_or(Ok(300), |n| n.parse())?;
    ensure!(requests > 0, "positive request count");
    let mut rows = Vec::new();
    for i in 0..=requests {
        if i % 100 == 0 {
            eprintln!("core request {i}/{requests}");
        }
        let a = &targets[i % targets.len()];
        let b = &targets[(i * 31 + 73) % targets.len()];
        let start = Instant::now();
        let found = search.route(&g, &m, a, b).context("route")?;
        let route_ms = start.elapsed().as_secs_f64() * 1000.0;
        let route = json!([found.weight.to_bits(), found.des, found.same_edge, found.settled]);
        search.trim();
        let start = Instant::now();
        fwd.forward_time_to(&g, &m, a, 1800.0, &targets);
        let reach_ms = start.elapsed().as_secs_f64() * 1000.0;
        fwd.result().map_err(|e| anyhow::anyhow!("reach {e:?}"))?;
        let bits = |v: Option<(f32, f32, f32)>| v.map(|(c, l, t)| [c.to_bits(), l.to_bits(), t.to_bits()]);
        let reach: Vec<_> = targets.iter().map(|s| bits(fwd.to_point(&g, &m, s))).collect();
        let reach_settled = fwd.settled;
        fwd.trim();
        let limit = found.weight + 3.0 * 600.0 + 120.0;
        let start = Instant::now();
        fwd.forward(&g, &m, a, b.point, limit);
        let forward_ms = start.elapsed().as_secs_f64() * 1000.0;
        let start = Instant::now();
        bwd.backward(&g, &m, b, a.point, limit);
        let backward_ms = start.elapsed().as_secs_f64() * 1000.0;
        fwd.result().and(bwd.result()).map_err(|e| anyhow::anyhow!("detour {e:?}"))?;
        let detours: Vec<_> = targets
            .iter()
            .map(|s| (bits(fwd.to_point(&g, &m, s)), bits(bwd.from_point(&g, &m, s))))
            .collect();
        let detour_settled = [fwd.settled, bwd.settled];
        fwd.trim();
        bwd.trim();
        if i > 0 {
            rows.push(json!({"id":i,"route_ms":route_ms,"reach_ms":reach_ms,"forward_ms":forward_ms,"backward_ms":backward_ms,"detour_ms":forward_ms+backward_ms,"route":route,"reach":reach,"reach_settled":reach_settled,"detours":detours,"detour_settled":detour_settled}));
        }
    }
    println!("{}", json!({"targets":targets.len(),"rows":rows}));
    Ok(())
}
