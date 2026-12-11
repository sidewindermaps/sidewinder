use crate::*;
use std::sync::{Barrier, mpsc};
use std::thread::{self, ThreadId};
use std::time::Duration;

fn app(workers: usize) -> App {
    let n = support::Network::new(&[[0, 0], [1000, 0]]);
    App::of(Map::new(Box::leak(Box::new(n.build())))).with_workers(workers)
}

/// Each side's answer, and the thread it ran on.
fn sides(app: &App, x: u64) -> ((u64, ThreadId), (u64, ThreadId)) {
    app.join(|| (x * 3, thread::current().id()), || (x + 1, thread::current().id()))
}

/// `f` within `secs`, or a deadlock.
fn finishes(secs: u64, f: impl FnOnce() + Send + 'static) {
    let (done, wait) = mpsc::channel();
    thread::spawn(move || {
        f();
        done.send(()).unwrap();
    });
    wait.recv_timeout(Duration::from_secs(secs)).expect("no deadlock");
}

#[test]
fn a_join_answers_as_one_after_the_other_helped_or_alone() {
    let app = app(4);
    let ((a, on_a), (b, on_b)) = sides(&app, 7);
    assert_eq!((a, b), (21, 8));
    assert_ne!(on_a, on_b, "an idle worker helps");
    assert_eq!(app.admission.search.available_permits(), 4, "and is given back");
    let search = app.admission.search.clone();
    let _busy = search.clone().try_acquire_many_owned(4).unwrap();
    let ((a, on_a), (b, on_b)) = sides(&app, 7);
    assert_eq!((a, b), (21, 8));
    assert_eq!(on_a, on_b, "with every worker busy, both run here");
    assert_eq!(on_a, thread::current().id());
}

#[test]
fn a_helper_panic_reaches_the_request() {
    let app = app(2);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| app.join(|| panic!("helper"), || 1)));
    assert!(caught.is_err());
    assert_eq!(app.admission.search.available_permits(), 2);
}

#[test]
fn requests_on_every_worker_at_once_never_wait_on_helpers() {
    for (workers, requests) in [(1, 1), (4, 4), (8, 8), (8, 3)] {
        let app = std::sync::Arc::new(app(workers));
        let app2 = app.clone();
        finishes(60, move || {
            let app = app2;
            let started = std::sync::Arc::new(Barrier::new(requests));
            let handles: Vec<_> = (0..requests)
                .map(|r| {
                    let (app, started) = (app.clone(), started.clone());
                    thread::spawn(move || {
                        // Its own worker, as `search_within_limits` takes it.
                        let _own = app.admission.search.clone().try_acquire_owned().expect("a worker");
                        started.wait();
                        if requests == workers {
                            assert!(app.admission.try_helper().is_none());
                        }
                        // Each looks before any is done and gives its worker back.
                        started.wait();
                        let mut sum = 0;
                        for x in 0..200u64 {
                            // Helpers asking for helpers of their own.
                            let ((a, _), ((b, _), (c, _))) = app.join(|| (x, thread::current().id()), || sides(&app, x + r as u64));
                            sum += a + b + c;
                        }
                        sum
                    })
                })
                .collect();
            let sums: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            for (r, sum) in sums.into_iter().enumerate() {
                let want: u64 = (0..200u64).map(|x| x + (x + r as u64) * 3 + (x + r as u64) + 1).sum();
                assert_eq!(sum, want);
            }
        });
        assert_eq!(app.admission.search.available_permits(), workers, "{workers} workers, {requests} requests");
    }
}

#[tokio::test]
async fn a_waiting_request_gets_the_next_worker_before_any_helper() {
    // Small pool (workers = 2, reserve = 0): waiting primary gets freed permit first;
    // once no waiter remains, the next idle worker can help.
    let app = app(2);
    let search = app.admission.search.clone();
    let (first, second) = (search.clone().try_acquire_owned().unwrap(), search.clone().try_acquire_owned().unwrap());
    let waiting = tokio::spawn({
        let search = search.clone();
        async move { search.acquire_owned().await.unwrap() }
    });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!waiting.is_finished(), "the request waits for a worker");
    drop(first);
    // The worker given back is the waiting request's, not a helper's.
    assert!(app.admission.try_helper().is_none());
    let theirs = waiting.await.unwrap();
    drop(second);
    let helper = app.admission.try_helper().expect("an idle worker");
    drop((theirs, helper));
    assert_eq!(search.available_permits(), 2);

    // Reserved pool (workers = 6, reserve = 2): waiting primary still wins first,
    // and helpers stay blocked until strictly more than `reserve` permits are free.
    let app6 = self::app(6);
    let search6 = app6.admission.search.clone();
    let mut held: Vec<_> = (0..6).map(|_| search6.clone().try_acquire_owned().unwrap()).collect();
    let waiting6 = tokio::spawn({
        let search6 = search6.clone();
        async move { search6.acquire_owned().await.unwrap() }
    });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!waiting6.is_finished(), "the request waits for a worker");
    drop(held.pop().unwrap());
    assert!(app6.admission.try_helper().is_none());
    assert!(app6.admission.try_helpers(3).is_empty());
    let theirs6 = waiting6.await.unwrap();
    // Freeing 1 then 2 permits stays within reserve (2): helpers stay blocked.
    drop(held.pop().unwrap());
    assert_eq!(search6.available_permits(), 1);
    assert!(app6.admission.try_helper().is_none());
    drop(held.pop().unwrap());
    assert_eq!(search6.available_permits(), 2);
    assert!(app6.admission.try_helper().is_none());
    // Freeing a 3rd permit exceeds reserve (2): exactly 1 helper is lent, leaving 2 free.
    drop(held.pop().unwrap());
    assert_eq!(search6.available_permits(), 3);
    let helper6 = app6.admission.try_helper().expect("one worker above reserve");
    assert_eq!(search6.available_permits(), 2);
    assert!(app6.admission.try_helper().is_none());
    drop((theirs6, helper6, held));
    assert_eq!(search6.available_permits(), 6);
}

#[test]
fn try_helpers_caps_at_available_and_returns_all_permits() {
    // Small pool (< 4 workers): helper_reserve == 0 so all idle workers can help.
    let small = app(3);
    assert_eq!(small.admission.helper_reserve(), 0);
    let hs = small.admission.try_helpers(4);
    assert_eq!(hs.len(), 3);
    assert_eq!(small.admission.search.available_permits(), 0);
    drop(hs);
    assert_eq!(small.admission.search.available_permits(), 3);

    // 4+ worker pool: leaves `helper_reserve()` permits free for incoming primary requests.
    let app = app(5);
    assert_eq!(app.admission.helper_reserve(), 1);
    let h = app.admission.try_helpers(3);
    assert_eq!(h.len(), 3);
    assert_eq!(app.admission.search.available_permits(), 2);
    let h2 = app.admission.try_helpers(4);
    assert_eq!(h2.len(), 1);
    assert_eq!(app.admission.search.available_permits(), 1);
    assert!(app.admission.try_helpers(2).is_empty());
    assert!(app.admission.try_helper().is_none());
    // A primary request can still acquire the reserved search slot immediately.
    let primary = app.admission.search.clone().try_acquire_owned().expect("reserved slot free for primary");
    assert_eq!(app.admission.search.available_permits(), 0);
    drop(primary);
    drop(h);
    assert_eq!(app.admission.search.available_permits(), 4);
    drop(h2);
    assert_eq!(app.admission.search.available_permits(), 5);
}

#[test]
fn helper_reserve_leaves_headroom_under_saturation_while_idle_scales_up() {
    for (workers, want_reserve) in [(0, 0), (1, 0), (2, 0), (3, 0), (4, 1), (5, 1), (6, 2), (8, 2), (12, 4)] {
        assert_eq!(app(workers).admission.helper_reserve(), want_reserve, "workers={workers}");
    }

    // On a 6-worker server (reserve = 2), an idle primary request can still
    // borrow all 3 helpers (4 threads total) while leaving 2 primary slots free.
    let app6 = self::app(6);
    let m1_primary = app6.admission.search.clone().try_acquire_owned().unwrap();
    let m1_helpers = app6.admission.try_helpers(3);
    assert_eq!(m1_helpers.len(), 3);
    assert_eq!(app6.admission.search.available_permits(), 2);

    // A second concurrent heavy request gets its primary permit immediately,
    // borrows 0 helpers (only 1 permit remains <= reserve), and still leaves
    // 1 search worker free for an incoming short city route.
    let m2_primary = app6.admission.search.clone().try_acquire_owned().unwrap();
    assert!(app6.admission.try_helpers(3).is_empty());
    assert!(app6.admission.try_helper().is_none());
    assert_eq!(app6.admission.search.available_permits(), 1);

    let short_route = app6.admission.search.clone().try_acquire_owned().expect("headroom for short route");
    drop((short_route, m2_primary, m1_helpers, m1_primary));
    assert_eq!(app6.admission.search.available_permits(), 6);
}

#[test]
fn concurrent_helper_borrowing_never_breaches_reserve() {
    let app = std::sync::Arc::new(app(6)); // reserve = 2 -> at most 4 helpers can ever be held at once
    let barrier = std::sync::Arc::new(Barrier::new(8));
    for _ in 0..20 {
        let held: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let app = app.clone();
                    let barrier = barrier.clone();
                    s.spawn(move || {
                        barrier.wait();
                        app.admission.try_helpers(3)
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(held.len(), 4, "at most workers - reserve helpers lent");
        assert_eq!(app.admission.search.available_permits(), 2, "reserve stayed intact");
        drop(held);
        assert_eq!(app.admission.search.available_permits(), 6);
    }
}
