use super::support::{Network, at, plain};
use sidewinder_core::car::CarWay;
use sidewinder_core::cost::{Metric, Params};
use sidewinder_core::graph::{Graph, W_BIKE, W_BIKE_BWD, W_BIKE_FWD, W_FOOT, W_ROUNDABOUT, W3_LEFT_HAND};
use sidewinder_core::instructions::{USE_ROUNDABOUT, instructions};
use sidewinder_core::kinds::RoadClass;
use sidewinder_core::route::assemble;
use sidewinder_core::search::Found;

/// A roundabout traffic goes round clockwise (north, east, south, west), as
/// in Britain and Japan. Arms: from the north, two-way (edge 0); to the
/// east, a footpath bikes may not use (edge 5); south and west, two-way
/// (edges 6 and 7).
fn roundabout() -> Graph {
    let mut n = Network::new(&[[0, 1000], [1000, 0], [0, -1000], [-1000, 0], [0, 5000], [5000, 0], [0, -5000], [-5000, 0]]);
    n.edge(4, 0);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0)] {
        n.edge(a, b).way.flags = W_BIKE | W_BIKE_FWD | W_ROUNDABOUT;
    }
    n.edge(1, 5).way.flags = W_FOOT;
    n.edge(2, 6);
    n.edge(3, 7);
    n.build()
}

#[derive(Clone, Copy)]
struct CircleSpec {
    radius: f64,
    ring_pts: usize,
    clockwise: bool,
    left_hand: bool,
    two_way_all: bool,
    alternating_first: bool,
    arms: usize,
    partial_tag: bool,
}

impl Default for CircleSpec {
    fn default() -> Self {
        Self {
            radius: 4500.0,
            ring_pts: 12,
            clockwise: false,
            left_hand: false,
            two_way_all: false,
            alternating_first: false,
            arms: 4,
            partial_tag: false,
        }
    }
}

fn car_circle_graph(spec: CircleSpec) -> Graph {
    // Place `ring_pts` vertices on a circle of `radius` (in 1e-7 deg units) at the equator,
    // plus `arms` external radial arm endpoints.
    let mut coords: Vec<[i32; 2]> = Vec::with_capacity(spec.ring_pts + spec.arms);
    for i in 0..spec.ring_pts {
        let frac = i as f64 / spec.ring_pts as f64;
        let angle = if spec.clockwise {
            std::f64::consts::PI - frac * std::f64::consts::TAU
        } else {
            std::f64::consts::PI + frac * std::f64::consts::TAU
        };
        coords.push([(spec.radius * angle.cos()).round() as i32, (spec.radius * angle.sin()).round() as i32]);
    }
    let step = spec.ring_pts / spec.arms;
    for a in 0..spec.arms {
        let idx = a * step;
        let [x, y] = coords[idx];
        coords.push([x * 3, y * 3]);
    }
    let mut n = Network::new(&coords);
    let mut car_ways: Vec<CarWay> = Vec::new();
    // Ring edges 0..ring_pts
    for i in 0..spec.ring_pts {
        let next = (i + 1) % spec.ring_pts;
        let s = n.edge(i as u32, next as u32);
        s.way.road_class = RoadClass::Primary as u8;
        if spec.left_hand {
            s.way.flags3 |= W3_LEFT_HAND;
        }
        if spec.partial_tag && i > 0 {
            s.way.flags |= W_ROUNDABOUT;
        }
        let bwd = if spec.two_way_all || (spec.alternating_first && i == 0) { 40 } else { 0 };
        car_ways.push(CarWay {
            fwd: 40,
            bwd,
            ..CarWay::default()
        });
    }
    // Arm edges: arm 0 is entry (ext -> ring[0]), arm 1 is incoming-only when alternating_first
    // (to verify incoming arms and reverse alternating ring edges aren't counted as exits),
    // remaining arms are two-way exits (ring[k] -> ext).
    for a in 0..spec.arms {
        let ring_v = (a * step) as u32;
        let ext_v = (spec.ring_pts + a) as u32;
        let (u, v, fwd, bwd) = if a == 0 || (spec.alternating_first && a == 1) {
            (ext_v, ring_v, 40, 0)
        } else {
            (ring_v, ext_v, 40, 40)
        };
        let s = n.edge(u, v);
        s.way.road_class = RoadClass::Primary as u8;
        if spec.left_hand {
            s.way.flags3 |= W3_LEFT_HAND;
        }
        car_ways.push(CarWay { fwd, bwd, ..CarWay::default() });
    }
    let mut g = n.build();
    g.car_ways = Box::leak(car_ways.into_boxed_slice());
    g
}

fn assemble_car(g: &Graph, m: &Metric, des: Vec<u32>) -> Vec<sidewinder_core::instructions::Instr> {
    let src = at(g, des[0] >> 1, 0.2);
    let dst = at(g, *des.last().unwrap() >> 1, 0.8);
    let r = assemble(
        g,
        m,
        &Found {
            des,
            sides: Vec::new(),
            weight: 0.0,
            same_edge: false,
            settled: 0,
        },
        &src,
        &dst,
    );
    instructions(g, m, &r)
}

#[test]
fn exits_count_only_ways_out_and_not_the_way_in() {
    let g = roundabout();
    let m = Metric::cached(&g, plain());
    assert!(!m.usable(5 * 2), "no bikes on the east arm");
    // In from partway along the north arm, round past the east arm (no way
    // out by bike) and the south arm (exit 1), and out on the west (exit 2).
    let found = Found {
        sides: Vec::new(),
        weight: 0.0,
        des: vec![0, 2, 4, 6, 14],
        same_edge: false,
        settled: 0,
    };
    let r = assemble(&g, &m, &found, &at(&g, 0, 0.5), &at(&g, 7, 0.5));
    let steps = instructions(&g, &m, &r);
    let round: Vec<_> = steps.iter().filter(|s| s.sign == USE_ROUNDABOUT).collect();
    assert_eq!(round.len(), 1);
    assert_eq!(round[0].text(), "At roundabout, take exit 2");
}

#[test]
fn untagged_smooth_traffic_circle_emits_roundabout_and_ignores_alternating_reverse_arcs() {
    // 12-vertex smooth CCW circle (~50 m radius, ~314 m perimeter), 4 arms, no W_ROUNDABOUT.
    // Edge 0 is bidirectional (like OSM oneway=alternating) and arm 1 is incoming-only:
    // entering on arm 0, traversing half the ring (edges 0..6), and exiting on arm 2
    // must emit exit 1 (neither reverse ring edges nor incoming arm 1 count as exits).
    let g = car_circle_graph(CircleSpec {
        alternating_first: true,
        ..CircleSpec::default()
    });
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let mut des = vec![12 * 2]; // arm 0 entry
    for e in 0..6u32 {
        des.push(e * 2);
    }
    des.push(14 * 2); // arm 2 exit
    let steps = assemble_car(&g, &m, des);
    let round: Vec<_> = steps.iter().filter(|s| s.sign == USE_ROUNDABOUT).collect();
    assert_eq!(round.len(), 1, "steps: {:?}", steps.iter().map(|s| s.text()).collect::<Vec<_>>());
    assert_eq!(round[0].exit, 1);
    assert_eq!(round[0].text(), "At roundabout, take exit 1");
}

#[test]
fn partially_tagged_roundabout_stitches_into_single_step() {
    // Edge 0 lacks W_ROUNDABOUT while edges 1..12 have it; traversing edges 0..6
    // past two-way arm 1 (exit 1) and out arm 2 (exit 2) must stitch into one step.
    let g = car_circle_graph(CircleSpec {
        partial_tag: true,
        ..CircleSpec::default()
    });
    let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
    let mut des = vec![12 * 2];
    for e in 0..6u32 {
        des.push(e * 2);
    }
    des.push(14 * 2);
    let steps = assemble_car(&g, &m, des);
    let round: Vec<_> = steps.iter().filter(|s| s.sign == USE_ROUNDABOUT).collect();
    assert_eq!(round.len(), 1, "steps: {:?}", steps.iter().map(|s| s.text()).collect::<Vec<_>>());
    assert_eq!(round[0].exit, 2);
}

#[test]
fn rectangular_block_two_way_loop_cul_de_sac_and_long_ring_are_not_roundabouts() {
    let cases = [
        // Rectangular 4-corner one-way city block (~250 m perimeter, 90° corners).
        (
            "rectangular block",
            car_circle_graph(CircleSpec {
                ring_pts: 4,
                ..CircleSpec::default()
            }),
            4usize,
            4usize,
        ),
        // Two-way circular street/park loop (zero strictly one-way edges).
        (
            "two-way loop",
            car_circle_graph(CircleSpec {
                two_way_all: true,
                ..CircleSpec::default()
            }),
            12usize,
            4usize,
        ),
        // 2-arm turnaround / cul-de-sac circle (< 3 external arms).
        (
            "two-arm loop",
            car_circle_graph(CircleSpec {
                arms: 2,
                ..CircleSpec::default()
            }),
            12usize,
            2usize,
        ),
        // Long ring road (~1,130 m perimeter > 500 m cap, like a large urban ring road).
        (
            "long ring road",
            car_circle_graph(CircleSpec {
                radius: 18000.0,
                ..CircleSpec::default()
            }),
            12usize,
            4usize,
        ),
    ];
    for (label, g, ring_pts, arms) in cases {
        let m = Metric::lazy(&g, Params::builtin("car", None).unwrap());
        let half = ring_pts / 2;
        let exit_arm = ring_pts + arms / 2;
        let mut des = vec![(ring_pts as u32) * 2];
        for e in 0..half as u32 {
            des.push(e * 2);
        }
        des.push((exit_arm as u32) * 2);
        let steps = assemble_car(&g, &m, des);
        assert!(
            steps.iter().all(|s| s.sign != USE_ROUNDABOUT),
            "{label} must not emit USE_ROUNDABOUT, got {:?}",
            steps.iter().map(|s| s.text()).collect::<Vec<_>>()
        );
    }
}

#[test]
fn left_hand_untagged_traffic_circle_requires_clockwise_direction() {
    // Left-hand-traffic CW untagged ring emits USE_ROUNDABOUT.
    let g_cw = car_circle_graph(CircleSpec {
        clockwise: true,
        left_hand: true,
        ..CircleSpec::default()
    });
    let m_cw = Metric::lazy(&g_cw, Params::builtin("car", None).unwrap());
    let mut des = vec![12 * 2];
    for e in 0..6u32 {
        des.push(e * 2);
    }
    des.push(14 * 2);
    let steps_cw = assemble_car(&g_cw, &m_cw, des.clone());
    let round: Vec<_> = steps_cw.iter().filter(|s| s.sign == USE_ROUNDABOUT).collect();
    assert_eq!(round.len(), 1);
    assert_eq!(round[0].exit, 2);

    // Same CW ring without W3_LEFT_HAND (wrong direction for right-hand traffic) does not.
    let g_wrong = car_circle_graph(CircleSpec {
        clockwise: true,
        ..CircleSpec::default()
    });
    let m_wrong = Metric::lazy(&g_wrong, Params::builtin("car", None).unwrap());
    let steps_wrong = assemble_car(&g_wrong, &m_wrong, des);
    assert!(steps_wrong.iter().all(|s| s.sign != USE_ROUNDABOUT));
}

#[test]
fn divided_approach_opposing_carriageway_at_entry_vertex_is_not_counted_as_exit() {
    // A divided boulevard enters at ring vertex 0 heading east; its opposing westbound
    // carriageway also departs vertex 0 back along the approach (~172° reversal).
    // That reverse carriageway must not be counted as exit 1 before moving onto the ring.
    let mut n = Network::new(&[
        [-2000, 0],    // 0: ring west (entry vertex)
        [0, -2000],    // 1: ring south
        [2000, 0],     // 2: ring east
        [0, 2000],     // 3: ring north
        [-8000, -400], // 4: divided approach incoming tail (heading slightly north-east into 0)
        [-8000, 400],  // 5: divided approach opposing exit head (heading back west-northwest from 0)
        [0, -8000],    // 6: south exit
    ]);
    n.edge(4, 0).way.flags = W_BIKE | W_BIKE_FWD; // edge 0: incoming carriageway
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0)] {
        n.edge(a, b).way.flags = W_BIKE | W_BIKE_FWD | W_ROUNDABOUT; // edges 1..=4
    }
    n.edge(0, 5).way.flags = W_BIKE | W_BIKE_FWD | W_BIKE_BWD; // edge 5: opposing carriageway leaving entry vertex
    n.edge(1, 6).way.flags = W_BIKE | W_BIKE_FWD; // edge 6: first real exit (south)
    let g = n.build();
    let m = Metric::cached(&g, plain());
    let found = Found {
        sides: Vec::new(),
        weight: 0.0,
        des: vec![0, 2, 12], // edge 0 -> ring edge 1 -> exit edge 6
        same_edge: false,
        settled: 0,
    };
    let r = assemble(&g, &m, &found, &at(&g, 0, 0.2), &at(&g, 6, 0.8));
    let steps = instructions(&g, &m, &r);
    let round: Vec<_> = steps.iter().filter(|s| s.sign == USE_ROUNDABOUT).collect();
    assert_eq!(round.len(), 1);
    assert_eq!(round[0].exit, 1, "opposing approach carriageway at entry must not inflate exit count");
}
