//! Offline, feature-gated counters. Never enable for latency measurements.
use crate::cost::Metric;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
struct Counts {
    key: String,
    calls: usize,
    seconds: usize,
    endpoint_calls: usize,
    repeats_while_reopened: usize,
    expanding: bool,
    reopening: bool,
    trace: Vec<u32>,
    directions: HashSet<u32>,
    settled: usize,
    states: HashSet<u32>,
}
#[derive(Default)]
struct Profile {
    current: Option<Counts>,
    seen: HashMap<String, HashSet<u32>>,
}
thread_local! { static PROFILE: RefCell<Profile> = RefCell::new(Profile::default()); }
pub struct Scope<'a, 'g>(&'a Metric<'g>);
pub fn begin<'a, 'g>(m: &'a Metric<'g>) -> Scope<'a, 'g> {
    PROFILE.with_borrow_mut(|p| {
        p.current = Some(Counts {
            key: format!("{:p}:{}", m.g, serde_json::to_string(&m.p).unwrap()),
            ..Counts::default()
        });
    });
    Scope(m)
}
pub fn compute(de: u32, seconds: bool) {
    PROFILE.with_borrow_mut(|p| {
        if let Some(c) = &mut p.current {
            c.calls += 1;
            c.seconds += usize::from(seconds);
            c.trace.push(de);
            c.endpoint_calls += usize::from(!c.expanding);
            if !c.directions.insert(de) && c.reopening {
                c.repeats_while_reopened += 1;
            }
        }
    });
}
pub fn settle(state: u32) {
    PROFILE.with_borrow_mut(|p| {
        if let Some(c) = &mut p.current {
            c.settled += 1;
            c.expanding = true;
            c.reopening = !c.states.insert(state);
        }
    });
}
impl Drop for Scope<'_, '_> {
    fn drop(&mut self) {
        PROFILE.with_borrow_mut(|p| {
            let c = p.current.take().unwrap();
            let seen = p.seen.entry(c.key).or_default();
            let overlap = c.directions.intersection(seen).count();
            eprintln!("lazy-profile {}", serde_json::json!({"compute": c.calls, "seconds": c.seconds, "endpoint_calls": c.endpoint_calls, "repeats_while_reopened": c.repeats_while_reopened, "unique": c.directions.len(), "seen_in_prior_search": overlap, "settled": c.settled, "reopened": c.settled - c.states.len()}));
            seen.extend(c.directions);
            if crate::env::var_os("PROFILE_PARTS").is_some() && !c.trace.is_empty() {
                eprintln!("lazy-parts {}", self.0.profile_parts(&c.trace));
            }
        });
    }
}
