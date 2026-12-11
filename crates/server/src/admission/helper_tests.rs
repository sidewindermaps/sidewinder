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
}

#[test]
fn try_helpers_caps_at_available_and_returns_all_permits() {
    let app = app(5);
    let h = app.admission.try_helpers(3);
    assert_eq!(h.len(), 3);
    assert_eq!(app.admission.search.available_permits(), 2);
    let h2 = app.admission.try_helpers(4);
    assert_eq!(h2.len(), 2);
    assert_eq!(app.admission.search.available_permits(), 0);
    assert!(app.admission.try_helpers(2).is_empty());
    drop(h);
    assert_eq!(app.admission.search.available_permits(), 3);
    drop(h2);
    assert_eq!(app.admission.search.available_permits(), 5);
}
