use super::support::{Network, at};
use sidewinder_core::{
    car::{CarExit, CarSign, CarWay},
    cost::{Metric, Params},
    graph::{self, Graph},
    instructions::{self, FINISH, KEEP_LEFT, KEEP_RIGHT, USE_ROUNDABOUT},
    kinds::RoadClass,
    route::{Route, assemble},
    search::Found,
};

fn strings(g: &mut Graph, names: &[&str]) {
    let mut bytes = Vec::new();
    let mut offsets = vec![0];
    for name in names {
        bytes.extend_from_slice(name.as_bytes());
        offsets.push(bytes.len() as u32);
    }
    g.str_bytes = Box::leak(bytes.into_boxed_slice());
    g.str_offsets = Box::leak(offsets.into_boxed_slice());
}

fn route(g: &Graph, m: &Metric, des: Vec<u32>, start: f64) -> Route {
    let src = at(g, des[0] >> 1, start);
    let dst = at(g, des[des.len() - 1] >> 1, 0.9);
    assemble(
        g,
        m,
        &Found {
            des,
            sides: vec![],
            weight: 0.0,
            same_edge: false,
            settled: 0,
        },
        &src,
        &dst,
    )
}

fn motorway() -> Graph {
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, -2000], [30000, -2000], [20000, 0]]);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (1, 4)] {
        let w = &mut n.edge(a, b).way;
        w.road_class = RoadClass::Motorway as u8;
        w.ref_ = 1;
    }
    n.streets[0].shape.insert(1, [5000, 0]);
    n.streets[1].way.link = 1;
    n.streets[1].way.name = 5;
    n.streets[2].way.ref_ = 4;
    n.flags[1] |= sidewinder_core::kinds::N_SIGNALS;
    let mut g = n.build();
    strings(&mut g, &["", "I 64;US 40", "Downtown", "40B", "I 70", "Ramp Road", "wrong"]);
    g.car_ways = Box::leak(
        vec![
            CarWay {
                fwd: 90,
                bwd: 0,
                ..CarWay::default()
            };
            g.n_ways()
        ]
        .into_boxed_slice(),
    );
    g.car_signs = Box::leak(
        vec![CarSign {
            way: 1,
            destination: 2,
            destination_ref: 4,
            junction_ref: 6,
        }]
        .into_boxed_slice(),
    );
    g.car_exits = Box::leak(
        vec![CarExit {
            node: 1,
            location: 1,
            point: graph::NONE,
            ref_: 3,
            name: 0,
        }]
        .into_boxed_slice(),
    );
    g
}

#[test]
fn car_exit_merge_names_fields_and_turn_seconds() {
    let g = motorway();
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let r = route(&g, &m, vec![0, 2, 4], 0.1);
    let s = instructions::instructions(&g, &m, &r);
    assert_eq!(s[0].name, "I 64 / US 40");
    assert_eq!(s[1].name, "Ramp Road");
    assert_eq!(s[1].text(), "Take exit 40B toward I 70 / Downtown");
    assert_eq!(s[1].car.as_ref().unwrap().exit.as_deref(), Some("40B"));
    assert_eq!(s[2].text(), "Merge onto I 70");
    assert_eq!(s[2].sign, 0);
    assert_eq!(s.last().unwrap().sign, FINISH);
    assert!(s.last().unwrap().car.is_none());
    let travel = m.seconds(2) as f64;
    assert!((r.pieces[1].secs - travel - m.turn(0, 2) as f64).abs() < 1e-5);
    assert!((s.iter().map(|i| i.time).sum::<f64>() - r.time).abs() < 1e-5);
    for model in ["safer", "walk-chill"] {
        let m = Metric::lazy(&g, Params::builtin(model, None).unwrap());
        let r = route(&g, &m, vec![0, 2, 4], 0.1);
        assert!(instructions::instructions(&g, &m, &r).iter().all(|s| s.car.is_none()));
    }
}

#[test]
fn geometry_exit_must_have_been_passed_and_junction_ref_is_fallback() {
    let mut g = motorway();
    g.car_exits = Box::leak(
        vec![CarExit {
            node: 99,
            location: 0,
            point: 1,
            ref_: 3,
            name: 0,
        }]
        .into_boxed_slice(),
    );
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    for (start, expected) in [(0.1, "40B"), (0.8, "wrong")] {
        let r = route(&g, &m, vec![0, 2, 4], start);
        assert_eq!(instructions::car_step(&g, &r, 1).exit.as_deref(), Some(expected));
    }
}

#[test]
fn signed_forks_keep_their_side_and_destination() {
    let mut g = motorway();
    let mut ways: Vec<_> = g.ways_iter().collect();
    ways[0].link = 1;
    ways[3].link = 1;
    g.set_v4_ways(Box::leak(ways.into_boxed_slice()));
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let r = route(&g, &m, vec![0, 2, 4], 0.1);
    let s = instructions::instructions(&g, &m, &r);
    assert_eq!(instructions::car_fork(&g, &m, &r, 1), Some(KEEP_RIGHT));
    assert!(matches!(s[1].sign, KEEP_LEFT | KEEP_RIGHT));
    assert!(s[1].text().contains("toward I 70 / Downtown"));
}

#[test]
fn roundabout_counts_only_car_exits() {
    let mut n = Network::new(&[[0, 0], [10000, 0], [10000, 10000], [20000, 10000], [0, 10000]]);
    n.edge(0, 1);
    n.edge(1, 2).way.flags |= graph::W_ROUNDABOUT;
    n.streets[1].way.link = 1;
    n.edge(2, 3).way.road_class = RoadClass::Motorway as u8;
    n.edge(1, 4); // A bike-only exit at the entry must not be counted.
    let mut g = n.build();
    g.car_ways = Box::leak(
        vec![
            CarWay {
                fwd: 30,
                bwd: 0,
                ..CarWay::default()
            },
            CarWay {
                fwd: 30,
                bwd: 0,
                ..CarWay::default()
            },
            CarWay {
                fwd: 30,
                bwd: 0,
                ..CarWay::default()
            },
            CarWay::default(),
        ]
        .into_boxed_slice(),
    );
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let r = route(&g, &m, vec![0, 2, 4], 0.1);
    let s = instructions::instructions(&g, &m, &r);
    let round = s.iter().find(|s| s.sign == USE_ROUNDABOUT).unwrap();
    assert_eq!(round.exit, 1);
    assert!(round.car.as_ref().unwrap().merge);
    assert!(round.text().starts_with("At roundabout, take exit 1"));
}

#[test]
fn motorway_ref_precedes_memorial_name_only_on_carriageways() {
    let mut g = motorway();
    let mut ways: Vec<_> = g.ways_iter().collect();
    ways[0].name = 5; // A memorial name alongside the motorway ref.
    ways[1].name = 5; // A named ramp still prefers its name.
    ways[2].name = 5;
    ways[2].ref_ = 0; // A motorway without a ref falls back to its name.
    g.set_v4_ways(Box::leak(ways.into_boxed_slice()));
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let r = route(&g, &m, vec![0, 2, 4], 0.1);
    let s = instructions::instructions(&g, &m, &r);
    assert_eq!(s[0].name, "I 64 / US 40");
    assert_eq!(s[0].text(), "Continue onto I 64 / US 40");
    assert_eq!(s[1].name, "Ramp Road");
    assert_eq!(s[2].name, "Ramp Road");
    assert_eq!(s[2].text(), "Merge onto Ramp Road");
}

#[test]
fn destination_named_ramp_uses_toward_for_every_sign() {
    use instructions::*;
    let mut g = motorway();
    let mut ways: Vec<_> = g.ways_iter().collect();
    ways[1].name = 0;
    ways[1].ref_ = 0;
    g.set_v4_ways(Box::leak(ways.into_boxed_slice()));
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let r = route(&g, &m, vec![2, 4], 0.1);
    let mut step = instructions::instructions(&g, &m, &r)[0].clone();
    assert_eq!(step.name, "I 70 / Downtown"); // The street field retains the label.
    for (sign, verb) in [
        (CONTINUE_ON_STREET, "Continue"),
        (TURN_SLIGHT_LEFT, "Turn slight left"),
        (TURN_LEFT, "Turn left"),
        (TURN_SHARP_LEFT, "Turn sharp left"),
        (TURN_SLIGHT_RIGHT, "Turn slight right"),
        (TURN_RIGHT, "Turn right"),
        (TURN_SHARP_RIGHT, "Turn sharp right"),
        (KEEP_LEFT, "Keep left"),
        (KEEP_RIGHT, "Keep right"),
        (U_TURN_LEFT, "Make a U-turn"),
        (U_TURN_RIGHT, "Make a U-turn"),
        (U_TURN_UNKNOWN, "Make a U-turn"),
        (USE_ROUNDABOUT, "At roundabout, take exit 1"),
    ] {
        step.sign = sign;
        assert_eq!(step.text(), format!("{verb} toward I 70 / Downtown"));
    }
}

#[test]
fn ferry_steps_omit_car_signs_on_boarding_and_leaving() {
    let mut g = motorway();
    let mut ways: Vec<_> = g.ways_iter().collect();
    ways[1].flags |= graph::W_FERRY;
    g.set_v4_ways(Box::leak(ways.into_boxed_slice()));
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let r = route(&g, &m, vec![0, 2, 4], 0.1);
    let steps = instructions::instructions(&g, &m, &r);
    let ferry: Vec<_> = steps.iter().filter(|s| s.ferry.is_some()).collect();
    assert_eq!(ferry.len(), 2);
    assert!(ferry.iter().all(|s| s.car.is_none()));
}

#[test]
fn same_name_straight_continuation_suppresses_redundant_continue_including_class_change() {
    // Straight continuation on a named arterial ("State Circle") past a 22-degree same-class
    // branch, even when the arterial transitions from primary to trunk, must not emit a
    // second "Continue onto State Circle" step.
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 0], [20000, -4000]]);
    n.edge(0, 1).way.road_class = RoadClass::Primary as u8;
    n.streets[0].way.name = 1;
    n.edge(1, 2).way.road_class = RoadClass::Trunk as u8;
    n.streets[1].way.name = 1;
    n.edge(1, 3).way.road_class = RoadClass::Primary as u8;
    n.streets[2].way.name = 2;
    let mut g = n.build();
    strings(&mut g, &["", "State Circle", "Kings Avenue"]);
    g.car_ways = Box::leak(
        vec![
            CarWay {
                fwd: 60,
                bwd: 0,
                ..CarWay::default()
            };
            g.n_ways()
        ]
        .into_boxed_slice(),
    );
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let r = route(&g, &m, vec![0, 2], 0.1);
    let steps = instructions::instructions(&g, &m, &r);
    assert_eq!(steps.len(), 2, "steps: {:?}", steps.iter().map(|s| s.text()).collect::<Vec<_>>());
    assert_eq!(steps[0].text(), "Continue onto State Circle");
    assert_eq!(steps[1].sign, FINISH);
}

#[test]
fn turn_banned_fork_arm_does_not_emit_spurious_keep() {
    // At node 1, edge 1 (straight-ish slight left, same name) and edge 2 (slight right)
    // form a fork; when edge 0 -> edge 2 is prohibited by a car turn ban, only edge 1 is
    // legal so no spurious Keep left instruction should be emitted.
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, 2500], [20000, -2500]]);
    for (a, b) in [(0, 1), (1, 2), (1, 3)] {
        let w = &mut n.edge(a, b).way;
        w.road_class = RoadClass::Primary as u8;
        w.name = 1;
    }
    n.flags[1] |= sidewinder_core::kinds::N_CAR_BAN;
    let mut g = n.build();
    strings(&mut g, &["", "Main Avenue"]);
    g.car_ways = Box::leak(
        vec![
            CarWay {
                fwd: 50,
                bwd: 0,
                ..CarWay::default()
            };
            g.n_ways()
        ]
        .into_boxed_slice(),
    );
    g.car_turn_bans = Box::leak(vec![[0, 4]].into_boxed_slice()); // ban edge 0 fwd -> edge 2 fwd
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let r = route(&g, &m, vec![0, 2], 0.1);
    let steps = instructions::instructions(&g, &m, &r);
    assert_eq!(steps.len(), 2, "steps: {:?}", steps.iter().map(|s| s.text()).collect::<Vec<_>>());
    assert_eq!(steps[0].text(), "Continue onto Main Avenue");
    assert_eq!(steps[1].sign, FINISH);
}

#[test]
fn leaving_named_street_onto_new_street_keeps_fork_cue_when_old_street_upgrades_class() {
    // Staying on "Plaza de la Cibeles" continues left as Trunk, while our route forks
    // right onto Primary "Calle de Alcalá". The higher-class continuation of the old street
    // must not suppress the Keep right cue onto the new street.
    let mut n = Network::new(&[[0, 0], [10000, 0], [20000, -3000], [20000, 2500]]);
    n.edge(0, 1).way.road_class = RoadClass::Primary as u8;
    n.streets[0].way.name = 1;
    n.edge(1, 2).way.road_class = RoadClass::Primary as u8;
    n.streets[1].way.name = 2;
    n.edge(1, 3).way.road_class = RoadClass::Trunk as u8;
    n.streets[2].way.name = 1;
    let mut g = n.build();
    strings(&mut g, &["", "Plaza de la Cibeles", "Calle de Alcalá"]);
    g.car_ways = Box::leak(
        vec![
            CarWay {
                fwd: 50,
                bwd: 0,
                ..CarWay::default()
            };
            g.n_ways()
        ]
        .into_boxed_slice(),
    );
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let r = route(&g, &m, vec![0, 2], 0.1);
    let steps = instructions::instructions(&g, &m, &r);
    assert_eq!(steps.len(), 3, "steps: {:?}", steps.iter().map(|s| s.text()).collect::<Vec<_>>());
    assert_eq!(steps[1].sign, KEEP_RIGHT);
    assert_eq!(steps[1].text(), "Keep right onto Calle de Alcalá");
}
