# Benchmarks: oxtel against the official OpenTelemetry Rust stack

_Phase 0, measured 2026-10-09._

## What's compared

- **Traces:** oxtel's `tracing` layer against `tracing-opentelemetry` 0.34 over `opentelemetry_sdk` 0.33. "`tracing` alone" is the registry with no layer: the floor.
- **Metrics:** oxtel's `metrics` recorder against `opentelemetry_sdk` 0.33 and `metrics-exporter-prometheus` 0.18, the most used `metrics` backend.
- **Logs** (added 2026-10-10): oxtel's log layer against `opentelemetry-appender-tracing` 0.33 over `opentelemetry_sdk` 0.33.

**Environment:** Apple M4 Pro (10 performance and 4 efficiency cores), 24 GiB RAM, macOS 26.6.2, rustc 1.94.1, release builds. It's a laptop with other work running, so absolute numbers vary; the comparisons hold across repeated runs except where noted.

**Measured on 2026-12-05:** the 64-thread counter and 8-thread histogram rows, and the sections on threads that collide, contended histograms, where the time goes and what was tried and not kept, ran on an Apple M5 Max (18 cores), 36 GiB RAM, macOS 27.2.1, rustc 1.94.1. Compare them with each other, not with the Phase 0 rows.

## Making it fair

- **Same work.** `tracing-opentelemetry` is told not to record what oxtel doesn't: source locations, thread ids, busy/idle timings. Both record span names, fields, events and parent links.
- **Instrumented-thread cost only, in the micro-benchmarks.** Both trace pipelines use a processor that drops finished spans, so they measure recording, building and handing over a span, not exporting.
- **The official SDK's metrics really aggregate.** A reader is attached; without one its instruments do nothing.
- **Cached handles are compared with cached handles.** The official SDK's bound instruments are behind its `experimental_metrics_bound_instruments` feature, which is enabled here.
- **End to end, each run is its own process.** The first `tracing` workload in a process allocates and frees tens of MiB of registry memory. Running both stacks in one process charged that to whichever ran first, so each run is isolated and warmed up. The receiver runs in the parent, so its decoding isn't charged to either stack.

## Traces: cost per operation on the instrumented thread

Median from criterion, with its 95% confidence interval. "vs oxtel" above 1 means slower than oxtel.

| Workload | `tracing` alone | oxtel | tracing-opentelemetry | vs oxtel |
|---|---|---|---|---|
| Span with 3 fields | 57.5 ns | **258 ns** | 671 ns | 2.60× |
| Same, not sampled | 54.9 ns | **83.7 ns** | 589 ns | 7.04× |
| Parent and 3 children | 167 ns | **852 ns** | 2.23 µs | 2.62× |
| Span with 5 events | 56.0 ns | **1.12 µs** | 1.67 µs | 1.49× |
| Current span context | | **29.5 ns** | 45.4 ns | 1.54× |

- **Unsampled spans are nearly free with oxtel**: about 29 ns over `tracing` alone. oxtel decides to sample when a span starts and records nothing for unsampled spans. `tracing-opentelemetry` builds the span either way.
- **"Current span context"** is what propagation and exemplars read on every use.

### A sampler that can change

A `SamplerHandle` lets a program change the sampler while it runs, as OpAMP's remote configuration does. Each span start then reads a version number, and its thread rereads the sampler only after a change. A provider built without a handle reads its fixed sampler as before.

Measured on 2026-12-05, interleaved, median of three rounds. The first two rows compare main with the branch that added the handle, for a provider with a fixed sampler. The last two compare a fixed sampler with a handle in the same build:

| Workload | Before | After |
|---|---|---|
| Span with 3 fields, fixed sampler | 169.7 ns | 166.5 ns |
| Same, not sampled | 62.9 ns | 63.3 ns |
| **Span with 3 fields, through a handle** | 166.8 ns (fixed) | 167.5 ns |
| **Same, not sampled** | 63.0 ns (fixed) | 64.3 ns |

So a fixed sampler costs what it did, and a handle adds about 1 ns to a span start.

## Metrics: cost per measurement

| Workload | oxtel | opentelemetry_sdk | metrics-exporter-prometheus |
|---|---|---|---|
| Counter, attributes on each call | **13.0 ns** | 22.9 ns (1.76×) | 36.2 ns (2.78×) |
| Histogram, attributes on each call | **19.6 ns** | 34.6 ns (1.76×) | 43.4 ns (2.21×) |
| Counter, cached handle | **2.0 ns** | 2.1 ns (1.04×) | 2.0 ns (1.00×) |
| Histogram, cached handle | **5.1 ns** | 8.9 ns (1.76×) | 9.1 ns (1.80×) |
| Counter, 8 threads on one series | **0.40–0.58 ns** | 20.4–65.1 ns | 44.8–76.9 ns |
| Counter, 64 threads on one series | **0.15 ns** | 10.8 ns (74×) | 23.7 ns (162×) |
| Histogram, 8 threads on one series | **0.87 ns** | 38.4 ns (44×) | 54.8 ns (63×) |

- **"Attributes on each call"** is the common pattern: `counter!("requests", "route" => r).increment(1)`, or `counter.add(1, &attrs)`. It includes looking the series up.
- **8 threads on one series** is the wall time for all eight threads' increments, divided by the number of increments. The ranges cover the runs on 2026-10-09 and three more on 2026-10-10, made while the machine was busy with other work. oxtel counters stay one atomic until threads actually contend for them. Then they spread across per-thread slots, each on its own cache line, and reading sums the slots. Under contention that makes an increment **35–190× cheaper** than the alternatives: 35–160× against the official SDK, and 77–190× against metrics-exporter-prometheus. The low ends pair oxtel's slowest run with each alternative's fastest, so no run has come closer. An uncontended counter keeps a single atomic and costs no extra memory. Before this change, oxtel took about 30 ns here and the official SDK swung between 20 and 51 ns.
- **64 threads on one series** (added 2026-12-05, one run) is many more threads than cores, as in a big worker pool or tokio's blocking pool.
- **Histogram, 8 threads on one series** (added 2026-12-05, median of three runs) is measured as the counter case is. Histograms adapt to contention the same way: see below.

### Threads that collide on a slot

On a contended counter each thread adds to one slot. Until 2026-12, a thread's slot was fixed by the order it first added in, so two busy threads that drew the same slot (the 1st and the 17th on a 16-slot counter, say) shared a cache line for as long as they ran. Now a thread whose compare-and-swap on its slot fails moves to another slot, as Java's `LongAdder` does (oxtel-perf t-001).

Measured on 2026-12-05, before and after, interleaved, median of three rounds:

| Workload | Before | After |
|---|---|---|
| Counter, 2 threads starting on one slot | 5.90 ns | **0.95 ns** (6.2× faster) |
| Counter, 64 threads on one series | 0.225 ns | **0.142 ns** (1.6×) |
| Counter, 8 threads on one series | 0.317 ns | **0.289 ns** (1.1×) |
| Counter, attributes on each call | 9.93 ns | 10.16 ns |
| Counter, cached handle | 1.56 ns | 1.63 ns |
| Histogram, attributes on each call | 14.44 ns | 14.43 ns |
| Histogram, cached handle | 4.37 ns | 4.37 ns |

- **"2 threads starting on one slot"** starts filler threads between two busy threads, so the two draw the same slot: the collision the old scheme never escaped.
- **The uncontended rows run the same code as before.** The cached-handle counter measured 0.07 ns slower in all three rounds, about a third of a clock cycle, which is code layout rather than work.

**Exemplars** (oxtel only, since the official Rust SDK doesn't record them): a histogram recorded inside a sampled span costs 6.1 ns with exemplars off and 54.9 ns with them on. The difference is reading the span context and timestamping the exemplar. It applies only to measurements inside sampled spans, under the default `trace_based` filter.

### Contended histograms

Until 2026-12, every thread recording into a histogram series updated the same atomics: the bucket's count, and the sum, minimum and maximum, each a compare-and-swap loop that spun while other threads wrote. Under contention oxtel was the slowest of the three. Now a series records into its shared atomics while one thread records at a time; when a thread finds another recording at the same moment, the series grows per-thread shards, each with its own counts, sum, minimum and maximum on cache lines of its own, and a collection merges them (oxtel-perf t-004). The minimum and maximum also write only when a value improves on them.

Measured on 2026-12-05, before and after, interleaved, median of three rounds:

| Workload | Before | After |
|---|---|---|
| Histogram, 8 threads on one series | 104.8 ns | **0.87 ns** (120× faster) |
| Histogram, attributes on each call | 14.30 ns | 13.49 ns |
| Histogram, cached handle | 4.31 ns | 4.33 ns |
| Histogram in a sampled span, exemplars off | 4.32 ns | 4.32 ns |
| Histogram in a sampled span, exemplars on | 40.5 ns | 40.0 ns |

A series that's never contended keeps its single set of atomics and costs no extra memory.

## Logs: cost per event on the instrumented thread

Both stacks use a processor that drops each record. Inside a span, both also run their trace layer (oxtel's, and `tracing-opentelemetry`), so records carry the span's trace context. A test in `bench/src/lib.rs` checks that both stacks really attach it, since the comparison is meaningless otherwise.

| Workload | `tracing` alone | oxtel | opentelemetry-appender-tracing | vs oxtel |
|---|---|---|---|---|
| Event with 3 fields and a message | 6.4 ns | 100–103 ns | **95–100 ns** | 0.95–0.97× |
| Span with an event in it | 66–69 ns | **523–567 ns** | 857–911 ns | 1.61–1.64× |

Ranges are over two runs.

- **A bare event is at parity**, within 3–5%. Both stacks make the same 2 heap allocations per event, for the message and the string value, 15 bytes in all; a test in `bench/tests/allocations.rs` keeps it that way. Before this, oxtel also allocated a `Vec` for each record's attributes and took 111 ns against 95 ns. Records now keep up to four attributes inline.
- **Inside a span, oxtel is about 1.6× faster**, mostly because its span is cheaper. That's the usual case in a service: a request's span with its log lines.

## End to end: OTLP/HTTP to a receiver

Four threads, each stack's batch processor at its defaults (queue 2048, batch 512), OTLP/HTTP protobuf to a receiver in another process, median of 3 runs. CPU per span is the child process's user and system time divided by spans produced. Peak heap is the child's live heap above its warmed-up level.

**Burst, fast backend** (as fast as the threads can go):

| Stack | Spans produced/s | Spans exported/s | Delivered | CPU per span | Peak heap |
|---|---|---|---|---|---|
| oxtel | 889,447 | **157,734** | 17.5% | **5.48 µs** | 1.4 MiB |
| tracing-opentelemetry + opentelemetry_sdk | 354,261 | 82,976 | 24.7% | 13.85 µs | 1.1 MiB |

**Burst, slow backend** (250 ms per request):

| Stack | Spans produced/s | Spans exported/s | Delivered | CPU per span | Peak heap |
|---|---|---|---|---|---|
| oxtel | 1,165,765 | 2,000 | 0.4% | **3.41 µs** | 1.4 MiB |
| tracing-opentelemetry + opentelemetry_sdk | 470,633 | 1,980 | 0.7% | 8.51 µs | 1.0 MiB |

**Paced at 40,000 spans/s for 5 s, fast backend:**

| Stack | Spans produced/s | Spans exported/s | Delivered | CPU per span | Peak heap |
|---|---|---|---|---|---|
| oxtel | 39,981 | 39,970 | 100.0% | **5.29 µs** | 0.6 MiB |
| tracing-opentelemetry + opentelemetry_sdk | 39,981 | 39,980 | 100.0% | 7.24 µs | 0.7 MiB |

Reading these:
- **In a burst, producers outrun any single export thread, so both stacks drop most spans.** Neither blocks the program, and both stay within about 1.5 MiB. oxtel exports **1.9×** as many spans per second and spends **2.5×** less CPU per span.
  - Its "delivered" share is lower only because it produces 2.5× as fast into a queue of the same size; spans exported per second is the measure that matters.
- **With a slow backend**, both export what the backend allows (512 spans per 250 ms) and memory stays bounded.
- **At a rate both sustain**, both deliver everything, and oxtel uses **27% less CPU** per span.

## Gate

Phase 0's gate was "oxtel equal or better on overhead". It passes.

- **Traces:** oxtel is better in every case, by 1.5 to 7 times.
- **Metrics:** better or equal everywhere. The one gap, a contended series, is closed by contention-adaptive counters and, since 2026-12, histograms.
- **End to end:** more throughput, less CPU, bounded memory.
- **Logs** (added after Phase 0): at parity for a bare event, and 1.6× faster for an event inside a span.

## Where the time goes

Profiled on 2026-12-05 (oxtel-perf t-005), before changing anything, to find the next speedups. Each criterion benchmark ran under macOS's `sample` for 8 seconds, and the end-to-end pipeline's oxtel process for one second of its burst. Shares are of the instrumented thread's samples. The allocation counts come from `bench/tests/allocations.rs`.

| Workload | Allocator (malloc and free) | Reading the clock | The rest |
|---|---|---|---|
| Span with 3 fields | 44% | 15% | 41% |
| Span with 5 events | 55% | 11% | 34% |
| Log event with 3 fields | 39% | 15% | 46% |
| Histogram with an exemplar | | 47% | 53%, most of it finding the current span |

- **The allocator is the biggest cost,** on this macOS at least: macOS 27's allocator reads the clock on every `free`. A span with 3 fields makes 4 allocations (561 bytes), against the official stack's 9 (1,217 bytes); a log event makes 2, as the official stack does. Inside a span, each event's fields are copied into owned values (`record_i64`, `record_debug` and `Value::from(&str)` are a third of that benchmark's time outside the allocator). Fewer allocations per span and per event would pay off most, but should be measured on Linux first, where `free` doesn't read the clock.
- **Clock reads:** a span reads the wall clock when it starts and when it ends, and each read is about 15% of the span. An exemplar's one read is about 47% of its cost, roughly 19 ns of its 36. A coarse clock for exemplars is the cheapest win here.
- **Finding the current span** is the other half of an exemplar, and all of "current span context": the dispatcher lookup, the registry's slab and the span's extensions. Keeping the current span's context in a thread-local as spans are entered and exited would make it one read.
- **Handing finished spans to the export thread:** in a burst, a producing thread spends 20% of its time in the hand-off. Every thread sends into one bounded channel, each span is boxed for it, and when the queue is full each dropped span bumps one counter that every thread shares. Per-thread buffers handed over in batches, and a contention-adaptive counter for drops, are the LongAdder-style fixes.
- **The export thread** spends its time turning spans into OTLP (43%), encoding and sending (36%); it isn't the bottleneck while producers outrun it.
- **Not profiled:** gauges updated from many threads, since no benchmark does that yet.

## Tried and not kept

- **Span attributes kept inline** (oxtel-perf t-006, 2026-12-05). A span kept its first few attributes inside itself instead of in a `Vec`, saving an allocation. Interleaved against main, median of three rounds: a span with 3 fields went from 177 to 166 ns, but a parent with 3 children went from 647 to 686 ns (6% slower), and a span with 5 events didn't change. It would also have changed the type of a public field, a breaking change. Not kept.
- **Contended counters growing their slots gradually** (oxtel-perf t-002, 2026-12-05). A contended counter took 2 slots at first and doubled them while threads still collided, instead of taking one per hardware thread at once. Memory fell by three quarters: 1,999 series each incremented by 8 threads at once took about 1,050 bytes each instead of 4,096 (`bench/tests/allocations.rs`). But finding a slot took one more step, and every variant tried was slower under contention in every round: 8 threads on one series 0.28–0.30 → 0.33–0.34 ns, 64 threads 0.14 → 0.17 ns. 4 KiB per contended series is at most 8 MiB for an instrument at its cardinality limit, and only series that threads really contend for pay it. Not kept.

## Follow-ups

- **Contended exponential histograms.** An exponential histogram series still records under one lock, so it doesn't spread out under contention as explicit-bucket histograms now do.
- **From the profile above,** most promising first: a coarse clock for exemplars; the current span's context kept in a thread-local; per-thread hand-off to the export queue with a contention-adaptive drop counter; and fewer allocations per span and per event, measured on Linux too.
- **Run these in CI on fixed hardware** to catch regressions. Shared CI runners are too noisy for absolute numbers.

## Reproducing

```bash
cargo bench -p oxtel-bench -- --warm-up-time 2 --measurement-time 4 --noplot
python3 bench/summarize.py target/criterion
cargo run --release -p oxtel-bench --bin pipeline
```
