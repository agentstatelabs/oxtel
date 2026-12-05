//! Heap allocations per log event, oxtel against the official stack. A log
//! record's attributes are kept inline, so oxtel allocates only for what
//! both must copy: the message and string values.

use std::alloc::System;

use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

/// The counts are for the whole process, so measurements take turns.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn event() {
    tracing::info!(user = "u-1", items = 3, cached = true, "listed items");
}

/// Allocations and bytes per event, after a warm-up.
fn per_event(dispatch: &tracing::Dispatch) -> (usize, usize) {
    tracing::dispatcher::with_default(dispatch, || {
        for _ in 0..100 {
            event();
        }
        let region = Region::new(GLOBAL);
        for _ in 0..1000 {
            event();
        }
        let change = region.change();
        (change.allocations / 1000, change.bytes_allocated / 1000)
    })
}

#[test]
fn a_log_event_allocates_no_more_than_the_official_stack() {
    let _turn = one_at_a_time();
    let (_oxtel, oxtel) = oxtel_bench::oxtel_logs(false);
    let (_otel, otel) = oxtel_bench::otel_logs(false);
    let (ours, theirs) = (per_event(&oxtel), per_event(&otel));
    println!("allocations, bytes per event: oxtel {ours:?}, official {theirs:?}");
    assert!(ours.0 <= theirs.0, "oxtel {ours:?}, official {theirs:?}");
    assert_eq!(ours, (2, 15), "the message and the one string value");
}

/// Heap that 1,999 counter series (just under the default cardinality
/// limit of 2,000) take on once `threads` threads increment every one of
/// them at once, so most become contended: bytes per series.
fn contended_series_bytes(threads: u64) -> f64 {
    const SERIES: usize = 1999;
    const ROUNDS: u64 = 200;
    let meters = oxtel_bench::oxtel_meters(false);
    let counters: Vec<metrics::Counter> = metrics::with_local_recorder(&meters.recorder(), || {
        (0..SERIES)
            .map(|i| metrics::counter!("requests", "route" => i.to_string()))
            .collect()
    });
    let go = std::sync::Barrier::new(threads as usize);
    let region = Region::new(GLOBAL);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                go.wait();
                for _ in 0..ROUNDS {
                    for counter in &counters {
                        counter.increment(1);
                    }
                }
            });
        }
    });
    let change = region.change();
    let grown = change.bytes_allocated as f64 - change.bytes_deallocated as f64;
    let families = meters.collect();
    let total: u64 = families
        .iter()
        .flat_map(|f| &f.points)
        .map(|p| match p.value {
            oxtel_sdk::metrics::PointValue::Counter(n) => n,
            _ => 0,
        })
        .sum();
    assert_eq!(
        total,
        threads * ROUNDS * SERIES as u64,
        "every increment counts"
    );
    grown / SERIES as f64
}

/// Prints what contended counter series cost; bench/RESULTS.md records it.
#[test]
fn contended_counter_memory() {
    let _turn = one_at_a_time();
    for threads in [2, 4, 8] {
        println!(
            "{threads} threads: {:.0} bytes per contended series",
            contended_series_bytes(threads)
        );
    }
}

/// Allocations and bytes per sampled span with 3 fields, after a warm-up.
fn per_span(dispatch: &tracing::Dispatch) -> (usize, usize) {
    let span = || {
        let span = tracing::info_span!("op", a = 1, b = "x", c = true);
        let _entered = span.enter();
    };
    tracing::dispatcher::with_default(dispatch, || {
        for _ in 0..100 {
            span();
        }
        let region = Region::new(GLOBAL);
        for _ in 0..1000 {
            span();
        }
        let change = region.change();
        (change.allocations / 1000, change.bytes_allocated / 1000)
    })
}

#[test]
fn a_span_allocates_less_than_the_official_stack() {
    let _turn = one_at_a_time();
    let (_oxtel, oxtel) = oxtel_bench::oxtel_traces(true);
    let (_otel, otel) = oxtel_bench::otel_traces(true);
    let (ours, theirs) = (per_span(&oxtel), per_span(&otel));
    println!("allocations, bytes per span: oxtel {ours:?}, official {theirs:?}");
    assert!(ours.0 <= theirs.0, "oxtel {ours:?}, official {theirs:?}");
}
