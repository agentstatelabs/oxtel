//! The cost of recording a measurement: oxtel's `metrics` recorder,
//! `metrics-exporter-prometheus` (the most used `metrics` backend), and the
//! official SDK.

use std::time::{Duration, Instant};

use criterion::{Criterion, criterion_group, criterion_main};
use opentelemetry::KeyValue;
use opentelemetry::metrics::MeterProvider as _;
use oxtel_bench::{otel_meters, oxtel_meters, oxtel_traces, prometheus_recorder};

/// The `metrics` macros, recording into `recorder`.
fn facade_cases(
    g: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    recorder: &dyn metrics::Recorder,
    name: &str,
    histogram: bool,
) {
    g.bench_function(name, |b| {
        metrics::with_local_recorder(recorder, || {
            if histogram {
                b.iter(|| metrics::histogram!("latency", "route" => "/items").record(0.042));
            } else {
                b.iter(|| metrics::counter!("requests", "route" => "/items").increment(1));
            }
        })
    });
}

fn per_call(c: &mut Criterion) {
    for histogram in [false, true] {
        let title = if histogram {
            "histogram, attributes on each call"
        } else {
            "counter, attributes on each call"
        };
        let mut g = c.benchmark_group(title);
        let oxtel = oxtel_meters(false).recorder();
        facade_cases(&mut g, &oxtel, "oxtel", histogram);
        let prometheus = prometheus_recorder();
        facade_cases(
            &mut g,
            &prometheus,
            "metrics-exporter-prometheus",
            histogram,
        );
        let provider = otel_meters();
        let meter = provider.meter("bench");
        let attrs = [KeyValue::new("route", "/items")];
        if histogram {
            let h = meter.f64_histogram("latency").build();
            g.bench_function("opentelemetry_sdk", |b| b.iter(|| h.record(0.042, &attrs)));
        } else {
            let counter = meter.u64_counter("requests").build();
            g.bench_function("opentelemetry_sdk", |b| b.iter(|| counter.add(1, &attrs)));
        }
        g.finish();
    }
}

fn handles(c: &mut Criterion) {
    let mut g = c.benchmark_group("counter, cached handle");
    let oxtel = oxtel_meters(false);
    let h = metrics::with_local_recorder(
        &oxtel.recorder(),
        || metrics::counter!("requests", "route" => "/items"),
    );
    g.bench_function("oxtel", |b| b.iter(|| h.increment(1)));
    let prometheus = prometheus_recorder();
    let h = metrics::with_local_recorder(
        &prometheus,
        || metrics::counter!("requests", "route" => "/items"),
    );
    g.bench_function("metrics-exporter-prometheus", |b| b.iter(|| h.increment(1)));
    let provider = otel_meters();
    let bound = provider
        .meter("bench")
        .u64_counter("requests")
        .build()
        .bind(&[KeyValue::new("route", "/items")]);
    g.bench_function("opentelemetry_sdk (bound, experimental)", |b| {
        b.iter(|| bound.add(1))
    });
    g.finish();

    let mut g = c.benchmark_group("histogram, cached handle");
    let h = metrics::with_local_recorder(
        &oxtel.recorder(),
        || metrics::histogram!("latency", "route" => "/items"),
    );
    g.bench_function("oxtel", |b| b.iter(|| h.record(0.042)));
    let h = metrics::with_local_recorder(
        &prometheus,
        || metrics::histogram!("latency", "route" => "/items"),
    );
    g.bench_function("metrics-exporter-prometheus", |b| {
        b.iter(|| h.record(0.042))
    });
    let bound = provider
        .meter("bench")
        .f64_histogram("latency")
        .build()
        .bind(&[KeyValue::new("route", "/items")]);
    g.bench_function("opentelemetry_sdk (bound, experimental)", |b| {
        b.iter(|| bound.record(0.042))
    });
    g.finish();
}

/// What an exemplar costs: recording inside a sampled span, with the
/// trace-based exemplar filter on and off.
fn exemplars(c: &mut Criterion) {
    let mut g = c.benchmark_group("histogram in a sampled span (oxtel)");
    let (_traces, dispatch) = oxtel_traces(true);
    for (name, on) in [("exemplars off", false), ("exemplars on", true)] {
        let meters = oxtel_meters(on);
        let h = metrics::with_local_recorder(
            &meters.recorder(),
            || metrics::histogram!("latency", "route" => "/items"),
        );
        g.bench_function(name, |b| {
            tracing::dispatcher::with_default(&dispatch, || {
                let span = tracing::info_span!("request");
                let _entered = span.enter();
                b.iter(|| h.record(0.042));
            })
        });
    }
    g.finish();
}

/// Eight threads incrementing one series at once.
fn contended(c: &mut Criterion) {
    const THREADS: u64 = 8;
    let mut g = c.benchmark_group("counter, 8 threads, one series");
    let run = |iters: u64, add: &(dyn Fn() + Sync)| -> Duration {
        let per_thread = iters.div_ceil(THREADS);
        let start = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    for _ in 0..per_thread {
                        add();
                    }
                });
            }
        });
        start.elapsed()
    };
    let oxtel = oxtel_meters(false);
    let h = metrics::with_local_recorder(&oxtel.recorder(), || metrics::counter!("requests"));
    g.bench_function("oxtel", |b| {
        b.iter_custom(|iters| run(iters, &|| h.increment(1)))
    });
    let prometheus = prometheus_recorder();
    let h = metrics::with_local_recorder(&prometheus, || metrics::counter!("requests"));
    g.bench_function("metrics-exporter-prometheus", |b| {
        b.iter_custom(|iters| run(iters, &|| h.increment(1)))
    });
    let provider = otel_meters();
    let counter = provider.meter("bench").u64_counter("requests").build();
    g.bench_function("opentelemetry_sdk", |b| {
        b.iter_custom(|iters| run(iters, &|| counter.add(1, &[])))
    });
    g.finish();
}

/// Eight threads recording into one histogram series at once. The values
/// vary, so the threads also contend for the minimum and maximum.
fn contended_histogram(c: &mut Criterion) {
    const THREADS: u64 = 8;
    let mut g = c.benchmark_group("histogram, 8 threads, one series");
    let run = |iters: u64, record: &(dyn Fn(f64) + Sync)| -> Duration {
        let per_thread = iters.div_ceil(THREADS);
        let start = Instant::now();
        std::thread::scope(|s| {
            for t in 0..THREADS {
                s.spawn(move || {
                    for i in 0..per_thread {
                        record(0.001 * ((i + t) % 500) as f64);
                    }
                });
            }
        });
        start.elapsed()
    };
    let oxtel = oxtel_meters(false);
    let h = metrics::with_local_recorder(&oxtel.recorder(), || metrics::histogram!("latency"));
    g.bench_function("oxtel", |b| {
        b.iter_custom(|iters| run(iters, &|v| h.record(v)))
    });
    let prometheus = prometheus_recorder();
    let h = metrics::with_local_recorder(&prometheus, || metrics::histogram!("latency"));
    g.bench_function("metrics-exporter-prometheus", |b| {
        b.iter_custom(|iters| run(iters, &|v| h.record(v)))
    });
    let provider = otel_meters();
    let histogram = provider.meter("bench").f64_histogram("latency").build();
    g.bench_function("opentelemetry_sdk", |b| {
        b.iter_custom(|iters| run(iters, &|v| histogram.record(v, &[])))
    });
    g.finish();
}

/// Many more threads than cores, all incrementing one series, as in a big
/// worker pool or tokio's blocking pool.
fn oversubscribed(c: &mut Criterion) {
    const THREADS: u64 = 64;
    let mut g = c.benchmark_group("counter, 64 threads, one series");
    let run = |iters: u64, add: &(dyn Fn() + Sync)| -> Duration {
        let per_thread = iters.div_ceil(THREADS);
        let start = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    for _ in 0..per_thread {
                        add();
                    }
                });
            }
        });
        start.elapsed()
    };
    let oxtel = oxtel_meters(false);
    let h = metrics::with_local_recorder(&oxtel.recorder(), || metrics::counter!("requests"));
    g.bench_function("oxtel", |b| {
        b.iter_custom(|iters| run(iters, &|| h.increment(1)))
    });
    let prometheus = prometheus_recorder();
    let h = metrics::with_local_recorder(&prometheus, || metrics::counter!("requests"));
    g.bench_function("metrics-exporter-prometheus", |b| {
        b.iter_custom(|iters| run(iters, &|| h.increment(1)))
    });
    let provider = otel_meters();
    let counter = provider.meter("bench").u64_counter("requests").build();
    g.bench_function("opentelemetry_sdk", |b| {
        b.iter_custom(|iters| run(iters, &|| counter.add(1, &[])))
    });
    g.finish();
}

/// Two busy threads that start on the same slot of an already contended
/// series. oxtel gives threads slots in the order they first add, so the
/// first and the slot count's-th share one: between them, one more thread
/// for every other slot.
fn colliding(c: &mut Criterion) {
    let slots = std::thread::available_parallelism()
        .map_or(8, |n| n.get())
        .next_power_of_two()
        .clamp(2, 64);
    let mut g = c.benchmark_group("counter, 2 threads starting on one slot (oxtel)");
    let oxtel = oxtel_meters(false);
    let h = metrics::with_local_recorder(&oxtel.recorder(), || metrics::counter!("requests"));
    // Contend first, so the series has its slots before the threads start.
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..100_000 {
                    h.increment(1);
                }
            });
        }
    });
    g.bench_function("oxtel", |b| {
        b.iter_custom(|iters| {
            let per_thread = iters.div_ceil(2);
            let go = &std::sync::Barrier::new(3);
            let h = &h;
            let (touched, touch) = std::sync::mpsc::channel();
            let busy = || {
                let touched = touched.clone();
                move || {
                    h.increment(1);
                    touched.send(()).unwrap();
                    go.wait();
                    for _ in 0..per_thread {
                        h.increment(1);
                    }
                }
            };
            std::thread::scope(|s| {
                let first = s.spawn(busy());
                touch.recv().unwrap();
                for _ in 1..slots {
                    s.spawn(|| h.increment(1)).join().unwrap();
                }
                let second = s.spawn(busy());
                touch.recv().unwrap();
                let start = Instant::now();
                go.wait();
                first.join().unwrap();
                second.join().unwrap();
                start.elapsed()
            })
        })
    });
    g.finish();
}

criterion_group!(
    benches,
    per_call,
    handles,
    exemplars,
    contended,
    oversubscribed,
    colliding,
    contended_histogram
);
criterion_main!(benches);
