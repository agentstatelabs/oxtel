//! Where metric values live, and the `metrics` facade recorder that fills
//! it.
//!
//! Registration looks the key up in one of 16 shards, keyed by the facade's
//! precomputed key hash. Recording through a handle is an atomic operation,
//! plus, inside a sampled span, an exemplar.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::metrics::data::Temporality;
use crate::metrics::exponential::ExpState;
use crate::metrics::view::{AttributeKeys, View, ViewAggregation};
use std::time::SystemTime;

use metrics::{Counter, CounterFn, Gauge, GaugeFn, Histogram, HistogramFn, Key, KeyName};
use metrics::{Metadata, Recorder, SharedString, Unit};

use crate::metrics::adder::{Adder, CacheLine, move_probe, probe, slot_count};
use crate::metrics::data::{Exemplar, HistogramPoint, MetricFamily, MetricKind, Point, PointValue};
use crate::metrics::units::ucum;
use crate::trace::{Scope, current_span_context};

/// Which measurements may become exemplars.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ExemplarFilter {
    /// Measurements made inside a sampled span. The specification's default.
    #[default]
    TraceBased,
    /// Every measurement, with trace ids when there is a span.
    AlwaysOn,
    /// None.
    AlwaysOff,
}

impl ExemplarFilter {
    /// `OTEL_METRICS_EXEMPLAR_FILTER`: `trace_based` (the default),
    /// `always_on` or `always_off`.
    pub fn from_env() -> Self {
        match std::env::var("OTEL_METRICS_EXEMPLAR_FILTER")
            .unwrap_or_default()
            .trim()
        {
            "always_on" => ExemplarFilter::AlwaysOn,
            "always_off" => ExemplarFilter::AlwaysOff,
            _ => ExemplarFilter::TraceBased,
        }
    }

    #[inline]
    fn capture(self, value: f64) -> Option<Exemplar> {
        let (trace_id, span_id) = match self {
            ExemplarFilter::AlwaysOff => return None,
            ExemplarFilter::TraceBased => {
                let cx = current_span_context().filter(|cx| cx.is_sampled())?;
                (Some(cx.trace_id), Some(cx.span_id))
            }
            ExemplarFilter::AlwaysOn => match current_span_context() {
                Some(cx) => (Some(cx.trace_id), Some(cx.span_id)),
                None => (None, None),
            },
        };
        Some(Exemplar {
            value,
            time: SystemTime::now(),
            trace_id,
            span_id,
        })
    }
}

/// Bucket bounds the semantic conventions advise for durations in seconds.
pub const SECONDS_BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// Bucket bounds the semantic conventions advise for
/// `db.client.operation.duration`: database calls run from about a
/// millisecond to seconds.
pub const DB_SECONDS_BUCKETS: [f64; 9] = [0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0];

/// Bucket bounds the GenAI conventions advise for a model call's duration
/// and its streaming chunks' timing, which run from tens of milliseconds to
/// over a minute.
pub const GENAI_SECONDS_BUCKETS: [f64; 14] = [
    0.01, 0.02, 0.04, 0.08, 0.16, 0.32, 0.64, 1.28, 2.56, 5.12, 10.24, 20.48, 40.96, 81.92,
];

/// Bucket bounds the GenAI conventions advise for the tokens one model call
/// uses: powers of four, from 1 to about 67 million.
pub const GENAI_TOKEN_BUCKETS: [f64; 14] = [
    1.0, 4.0, 16.0, 64.0, 256.0, 1024.0, 4096.0, 16384.0, 65536.0, 262144.0, 1048576.0, 4194304.0,
    16777216.0, 67108864.0,
];

/// The specification's default explicit bucket bounds.
pub const DEFAULT_BUCKETS: [f64; 15] = [
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0,
];

/// The attribute marking the series that collects measurements past the
/// cardinality limit.
pub const OVERFLOW_ATTRIBUTE: &str = "otel.metric.overflow";

pub(crate) struct Config {
    pub(crate) cardinality_limit: usize,
    pub(crate) exemplar_filter: ExemplarFilter,
    pub(crate) buckets: Vec<(String, Arc<[f64]>)>,
    /// How many readers want deltas: each gets its own minimum and maximum
    /// per histogram, reset when it collects.
    pub(crate) interval_slots: usize,
    /// Keep histograms in exponential buckets too, with this size and
    /// scale, for readers that want them.
    pub(crate) exponential: Option<(u32, i8)>,
    /// The views, in order: the first that selects an instrument applies.
    pub(crate) views: Vec<View>,
}

/// What one collection wants.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Collection {
    /// Histograms in exponential buckets, where they're kept.
    pub(crate) exponential: bool,
    /// The reader's minimum-and-maximum slot: histograms' min and max are
    /// then those since its previous collection, and start again.
    pub(crate) interval: Option<usize>,
}

/// The facade's key hash is computed once per key; pass it through.
#[derive(Default)]
struct PassThrough(u64);

impl Hasher for PassThrough {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v;
    }
}

type KeyMap<V> = HashMap<Key, V, BuildHasherDefault<PassThrough>>;

const SHARDS: usize = 16;

#[derive(Clone)]
enum Entry {
    Counter(Arc<CounterCell>),
    Gauge(Arc<GaugeCell>),
    Histogram(Arc<HistogramCell>),
    /// The name is already registered as another kind.
    Unusable,
}

struct Instrument {
    /// The metric's name: the instrument's, or a view's.
    name: String,
    kind: MetricKind,
    scope: Scope,
    unit: Mutex<Option<String>>,
    description: Mutex<Option<String>>,
    bounds: Arc<[f64]>,
    series: Mutex<HashMap<Vec<(String, String)>, Entry>>,
    /// What a view changed.
    shape: Shape,
}

/// What a view changes about an instrument's metric.
#[derive(Clone, Debug)]
struct Shape {
    /// Not recorded at all.
    dropped: bool,
    /// A description the view gave, which `describe` doesn't replace.
    fixed_description: bool,
    attribute_keys: Option<AttributeKeys>,
    cardinality_limit: usize,
    record_min_max: bool,
    /// Exponential buckets, for every reader, with this size and scale.
    exponential: Option<(u32, i8)>,
}

pub(crate) struct Store {
    shards: Box<[RwLock<KeyMap<Entry>>]>,
    instruments: RwLock<HashMap<String, Arc<Instrument>>>,
    descriptions: Mutex<HashMap<String, (Option<Unit>, String)>>,
    config: Config,
    start_time: SystemTime,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Store {
    pub(crate) fn new(config: Config) -> Self {
        Store {
            shards: (0..SHARDS).map(|_| RwLock::default()).collect(),
            instruments: RwLock::default(),
            descriptions: Mutex::default(),
            config,
            start_time: SystemTime::now(),
        }
    }

    pub(crate) fn start_time(&self) -> SystemTime {
        self.start_time
    }

    fn describe(&self, name: &str, unit: Option<Unit>, description: &str) {
        lock(&self.descriptions).insert(name.to_string(), (unit, description.to_string()));
        if let Some(instrument) = self
            .instruments
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
        {
            if let Some(unit) = unit.and_then(ucum) {
                *lock(&instrument.unit) = Some(unit.to_string());
            }
            if !instrument.shape.fixed_description {
                *lock(&instrument.description) = Some(description.to_string());
            }
        }
    }

    fn register(&self, kind: MetricKind, key: &Key, meta: &Metadata<'_>) -> Entry {
        let shard = &self.shards[(key.get_hash() as usize) % SHARDS];
        if let Some(entry) = shard.read().unwrap_or_else(|e| e.into_inner()).get(key) {
            return entry.clone();
        }
        let entry = self.create(kind, key, meta);
        shard
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.clone())
            .or_insert(entry)
            .clone()
    }

    fn instrument(&self, kind: MetricKind, name: &str, meta: &Metadata<'_>) -> Arc<Instrument> {
        if let Some(i) = self
            .instruments
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
        {
            return Arc::clone(i);
        }
        let mut instruments = self.instruments.write().unwrap_or_else(|e| e.into_inner());
        let instrument = instruments.entry(name.to_string()).or_insert_with(|| {
            let (unit, description) = match lock(&self.descriptions).get(name) {
                Some((unit, description)) => (
                    unit.and_then(ucum).map(str::to_string),
                    Some(description.clone()),
                ),
                None => (None, None),
            };
            let mut bounds = self.bounds_for(name, unit.as_deref());
            let target = meta.target();
            let scope = target.split("::").next().unwrap_or(target).to_string();
            let view = self
                .config
                .views
                .iter()
                .find(|v| v.selects(name, kind, unit.as_deref(), &scope));
            let mut shape = Shape {
                dropped: false,
                fixed_description: false,
                attribute_keys: None,
                cardinality_limit: self.config.cardinality_limit,
                record_min_max: true,
                exponential: None,
            };
            let mut description = description;
            if let Some(view) = view {
                if let Some(d) = &view.description {
                    description = Some(d.clone());
                    shape.fixed_description = true;
                }
                shape.attribute_keys.clone_from(&view.attribute_keys);
                if let Some(limit) = view.cardinality_limit {
                    shape.cardinality_limit = limit;
                }
                match &view.aggregation {
                    None | Some(ViewAggregation::Default) => {}
                    Some(ViewAggregation::Drop) => shape.dropped = true,
                    Some(ViewAggregation::ExplicitBuckets {
                        boundaries,
                        record_min_max,
                    }) => {
                        let mut b: Vec<f64> =
                            boundaries.iter().copied().filter(|b| !b.is_nan()).collect();
                        b.sort_by(f64::total_cmp);
                        b.dedup();
                        bounds = b.into();
                        shape.record_min_max = *record_min_max;
                    }
                    Some(ViewAggregation::Exponential {
                        max_size,
                        max_scale,
                        record_min_max,
                    }) => {
                        shape.exponential = Some((*max_size, *max_scale));
                        shape.record_min_max = *record_min_max;
                    }
                }
            }
            Arc::new(Instrument {
                name: view
                    .and_then(|v| v.name.clone())
                    .unwrap_or_else(|| name.to_string()),
                kind,
                scope: Scope {
                    name: Cow::Owned(scope),
                    version: None,
                },
                unit: Mutex::new(unit),
                description: Mutex::new(description),
                bounds,
                series: Mutex::default(),
                shape,
            })
        });
        Arc::clone(instrument)
    }

    fn bounds_for(&self, name: &str, unit: Option<&str>) -> Arc<[f64]> {
        if let Some((_, bounds)) = self.config.buckets.iter().find(|(n, _)| n == name) {
            return Arc::clone(bounds);
        }
        match (name, unit) {
            ("db.client.operation.duration", Some("s")) => Arc::from(DB_SECONDS_BUCKETS.as_slice()),
            (
                "gen_ai.client.inference.duration"
                | "gen_ai.client.operation.duration"
                | "gen_ai.client.inference.time_to_first_chunk"
                | "gen_ai.client.inference.time_per_output_chunk",
                Some("s"),
            ) => Arc::from(GENAI_SECONDS_BUCKETS.as_slice()),
            (
                "gen_ai.client.inference.operation.input_tokens"
                | "gen_ai.client.inference.operation.output_tokens",
                _,
            ) => Arc::from(GENAI_TOKEN_BUCKETS.as_slice()),
            (_, Some("s")) => Arc::from(SECONDS_BUCKETS.as_slice()),
            _ => Arc::from(DEFAULT_BUCKETS.as_slice()),
        }
    }

    fn create(&self, kind: MetricKind, key: &Key, meta: &Metadata<'_>) -> Entry {
        let instrument = self.instrument(kind, key.name(), meta);
        if instrument.kind != kind || instrument.shape.dropped {
            return Entry::Unusable;
        }
        let mut labels: Vec<(String, String)> = key
            .labels()
            .map(|l| (l.key().to_string(), l.value().to_string()))
            .collect();
        labels.sort();
        labels.dedup_by(|later, earlier| later.0 == earlier.0);
        if let Some(keys) = &instrument.shape.attribute_keys {
            labels.retain(|(k, _)| keys.keeps(k));
        }
        let mut series = lock(&instrument.series);
        if let Some(entry) = series.get(&labels) {
            return entry.clone();
        }
        let overflow = vec![(OVERFLOW_ATTRIBUTE.to_string(), "true".to_string())];
        let labels = if series.len() + 1 >= instrument.shape.cardinality_limit.max(1) {
            if let Some(entry) = series.get(&overflow) {
                return entry.clone();
            }
            overflow
        } else {
            labels
        };
        let filter = self.config.exemplar_filter;
        let entry = match kind {
            MetricKind::Counter => Entry::Counter(Arc::new(CounterCell {
                value: Adder::new(),
                exemplar: Mutex::new(None),
                filter,
            })),
            MetricKind::Gauge => Entry::Gauge(Arc::new(GaugeCell {
                bits: AtomicU64::new(0f64.to_bits()),
            })),
            MetricKind::Histogram => {
                let buckets = instrument.bounds.len() + 1;
                Entry::Histogram(Arc::new(HistogramCell {
                    bounds: Arc::clone(&instrument.bounds),
                    counts: (0..buckets).map(|_| AtomicU64::new(0)).collect(),
                    sum: AtomicU64::new(0f64.to_bits()),
                    min: AtomicU64::new(f64::INFINITY.to_bits()),
                    max: AtomicU64::new(f64::NEG_INFINITY.to_bits()),
                    shards: OnceLock::new(),
                    exemplars: Mutex::new(vec![None; buckets]),
                    filter,
                    intervals: (0..self.config.interval_slots)
                        .map(|_| {
                            (
                                AtomicU64::new(f64::INFINITY.to_bits()),
                                AtomicU64::new(f64::NEG_INFINITY.to_bits()),
                            )
                        })
                        .collect(),
                    exponential: instrument
                        .shape
                        .exponential
                        .or(self.config.exponential)
                        .map(|(size, scale)| Mutex::new(ExpState::new(size, scale))),
                    always_exponential: instrument.shape.exponential.is_some(),
                    record_min_max: instrument.shape.record_min_max,
                }))
            }
        };
        series.insert(labels, entry.clone());
        entry
    }

    /// Every metric, cumulative, with histograms in explicit buckets.
    pub(crate) fn collect(&self) -> Vec<MetricFamily> {
        self.collect_with(Collection::default())
    }

    pub(crate) fn collect_with(&self, collection: Collection) -> Vec<MetricFamily> {
        let time = SystemTime::now();
        let mut instruments: Vec<Arc<Instrument>> = self
            .instruments
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        instruments.retain(|i| !i.shape.dropped);
        instruments.sort_by(|a, b| a.name.cmp(&b.name));
        instruments
            .into_iter()
            .map(|instrument| {
                let mut points: Vec<Point> = lock(&instrument.series)
                    .iter()
                    .filter_map(|(labels, entry)| entry.point(labels, collection))
                    .collect();
                points.sort_by(|a, b| a.attributes.cmp(&b.attributes));
                MetricFamily {
                    name: instrument.name.clone(),
                    description: lock(&instrument.description).clone(),
                    unit: lock(&instrument.unit).clone(),
                    kind: instrument.kind,
                    scope: instrument.scope.clone(),
                    points,
                    temporality: Temporality::Cumulative,
                    start_time: self.start_time,
                    time,
                }
            })
            .collect()
    }
}

impl Entry {
    fn point(&self, labels: &[(String, String)], collection: Collection) -> Option<Point> {
        let (value, exemplar) = match self {
            Entry::Counter(c) => (
                PointValue::Counter(c.value.sum()),
                lock(&c.exemplar).clone(),
            ),
            Entry::Gauge(g) => (
                PointValue::Gauge(f64::from_bits(g.bits.load(Ordering::Relaxed))),
                None,
            ),
            Entry::Histogram(h) => (h.snapshot(collection), None),
            Entry::Unusable => return None,
        };
        Some(Point {
            attributes: labels.to_vec(),
            value,
            exemplar,
        })
    }
}

struct CounterCell {
    value: Adder,
    exemplar: Mutex<Option<Exemplar>>,
    filter: ExemplarFilter,
}

impl CounterFn for CounterCell {
    #[inline]
    fn increment(&self, value: u64) {
        self.value.add(value);
        if self.filter != ExemplarFilter::AlwaysOff
            && let Some(e) = self.filter.capture(value as f64)
            && let Ok(mut slot) = self.exemplar.try_lock()
        {
            *slot = Some(e);
        }
    }

    fn absolute(&self, value: u64) {
        self.value.raise_to(value);
    }
}

struct GaugeCell {
    bits: AtomicU64,
}

/// Apply `f` to the `f64` stored in `cell`, atomically.
fn update_f64(cell: &AtomicU64, f: impl Fn(f64) -> f64) {
    let mut current = cell.load(Ordering::Relaxed);
    loop {
        let next = f(f64::from_bits(current)).to_bits();
        match cell.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

impl GaugeFn for GaugeCell {
    fn increment(&self, value: f64) {
        update_f64(&self.bits, |v| v + value);
    }
    fn decrement(&self, value: f64) {
        update_f64(&self.bits, |v| v - value);
    }
    fn set(&self, value: f64) {
        self.bits.store(value.to_bits(), Ordering::Relaxed);
    }
}

/// Lower the `f64` in `cell` to `value`, writing only if it is lower.
fn lower(cell: &AtomicU64, value: f64) {
    let mut current = cell.load(Ordering::Relaxed);
    while value < f64::from_bits(current) {
        match cell.compare_exchange_weak(
            current,
            value.to_bits(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

/// Raise the `f64` in `cell` to `value`, writing only if it is higher.
fn raise(cell: &AtomicU64, value: f64) {
    let mut current = cell.load(Ordering::Relaxed);
    while value > f64::from_bits(current) {
        match cell.compare_exchange_weak(
            current,
            value.to_bits(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

/// Add `value` to the `f64` in `cell` with one compare-and-swap. Fails if
/// another thread changed it meanwhile: that thread is recording into the
/// same cell at the same moment.
fn try_add_f64(cell: &AtomicU64, value: f64) -> bool {
    let current = cell.load(Ordering::Relaxed);
    cell.compare_exchange(
        current,
        (f64::from_bits(current) + value).to_bits(),
        Ordering::Relaxed,
        Ordering::Relaxed,
    )
    .is_ok()
}

const PER_LINE: usize = 16;

/// A contended histogram's per-thread shards, as a counter's slots are:
/// each holds its own bucket counts, sum, minimum and maximum, starting on
/// a cache line of its own, and a collection merges them.
struct Shards {
    /// How many shards: a power of two.
    count: usize,
    /// Cache lines per shard.
    lines: usize,
    /// Each shard's counts, then its sum, minimum and maximum.
    cells: Box<[CacheLine<[AtomicU64; PER_LINE]>]>,
    buckets: usize,
}

impl Shards {
    fn new(count: usize, buckets: usize) -> Self {
        let lines = (buckets + 3).div_ceil(PER_LINE);
        let shards = Shards {
            count,
            lines,
            cells: (0..count * lines)
                .map(|_| CacheLine(std::array::from_fn(|_| AtomicU64::new(0))))
                .collect(),
            buckets,
        };
        for shard in 0..count {
            shards
                .cell(shard, buckets + 1)
                .store(f64::INFINITY.to_bits(), Ordering::Relaxed);
            shards
                .cell(shard, buckets + 2)
                .store(f64::NEG_INFINITY.to_bits(), Ordering::Relaxed);
        }
        shards
    }

    #[inline]
    fn cell(&self, shard: usize, i: usize) -> &AtomicU64 {
        &self.cells[shard * self.lines + i / PER_LINE].0[i % PER_LINE]
    }

    /// Record into this thread's shard, moving the thread to another if a
    /// thread sharing its shard is recording at the same moment.
    #[inline]
    fn record(&self, bucket: usize, value: f64) {
        let mask = self.count - 1;
        let mut shard = probe() & mask;
        if !try_add_f64(self.cell(shard, self.buckets), value) {
            shard = move_probe() & mask;
            update_f64(self.cell(shard, self.buckets), |s| s + value);
        }
        self.cell(shard, bucket).fetch_add(1, Ordering::Relaxed);
        lower(self.cell(shard, self.buckets + 1), value);
        raise(self.cell(shard, self.buckets + 2), value);
    }

    /// Add the shards' counts, sum, minimum and maximum to these.
    fn merge(&self, counts: &mut [u64], sum: &mut f64, min: &mut f64, max: &mut f64) {
        for shard in 0..self.count {
            for (i, count) in counts.iter_mut().enumerate() {
                *count += self.cell(shard, i).load(Ordering::Relaxed);
            }
            *sum += f64::from_bits(self.cell(shard, self.buckets).load(Ordering::Relaxed));
            *min = min.min(f64::from_bits(
                self.cell(shard, self.buckets + 1).load(Ordering::Relaxed),
            ));
            *max = max.max(f64::from_bits(
                self.cell(shard, self.buckets + 2).load(Ordering::Relaxed),
            ));
        }
    }
}

struct HistogramCell {
    bounds: Arc<[f64]>,
    counts: Box<[AtomicU64]>,
    sum: AtomicU64,
    min: AtomicU64,
    max: AtomicU64,
    /// Per-thread shards, made the first time threads contend.
    shards: OnceLock<Shards>,
    exemplars: Mutex<Vec<Option<Exemplar>>>,
    filter: ExemplarFilter,
    /// The minimum and maximum since each delta reader's previous
    /// collection.
    intervals: Box<[(AtomicU64, AtomicU64)]>,
    /// The same values in exponential buckets, when a reader wants them.
    exponential: Option<Mutex<ExpState>>,
    /// A view asked for exponential buckets, so every reader gets them.
    always_exponential: bool,
    /// Report the minimum and maximum, unless a view says not to.
    record_min_max: bool,
}

impl HistogramFn for HistogramCell {
    fn record(&self, value: f64) {
        if value.is_nan() {
            return;
        }
        let bucket = self.bounds.partition_point(|&bound| bound < value);
        if let Some(shards) = self.shards.get() {
            shards.record(bucket, value);
        } else if try_add_f64(&self.sum, value) {
            self.counts[bucket].fetch_add(1, Ordering::Relaxed);
            lower(&self.min, value);
            raise(&self.max, value);
        } else {
            // Another thread is recording into this series at the same
            // moment: spread out from now on.
            self.shards
                .get_or_init(|| Shards::new(slot_count(), self.counts.len()))
                .record(bucket, value);
        }
        for (min, max) in &self.intervals {
            lower(min, value);
            raise(max, value);
        }
        if let Some(exponential) = &self.exponential {
            lock(exponential).record(value);
        }
        if let Some(e) = self.filter.capture(value)
            && let Ok(mut slots) = self.exemplars.try_lock()
        {
            slots[bucket] = Some(e);
        }
    }
}

impl HistogramCell {
    fn snapshot(&self, collection: Collection) -> PointValue {
        // Since the reader's previous collection, if it wants deltas.
        let interval = collection
            .interval
            .and_then(|slot| self.intervals.get(slot))
            .map(|(min, max)| {
                let min = f64::from_bits(min.swap(f64::INFINITY.to_bits(), Ordering::Relaxed));
                let max = f64::from_bits(max.swap(f64::NEG_INFINITY.to_bits(), Ordering::Relaxed));
                (
                    min.is_finite().then_some(min),
                    max.is_finite().then_some(max),
                )
            });
        if (collection.exponential || self.always_exponential)
            && let Some(exponential) = &self.exponential
        {
            let mut point = lock(exponential).snapshot();
            if let Some((min, max)) = interval {
                (point.min, point.max) = (min, max);
            }
            if !self.record_min_max {
                (point.min, point.max) = (None, None);
            }
            point.exemplars = lock(&self.exemplars).iter().flatten().cloned().collect();
            return PointValue::ExponentialHistogram(point);
        }
        let mut point = self.explicit();
        if let Some((min, max)) = interval {
            (point.min, point.max) = (min, max);
        }
        if !self.record_min_max {
            (point.min, point.max) = (None, None);
        }
        PointValue::Histogram(point)
    }

    fn explicit(&self) -> HistogramPoint {
        let mut bucket_counts: Vec<u64> = self
            .counts
            .iter()
            .map(|c| c.load(Ordering::Relaxed))
            .collect();
        let mut sum = f64::from_bits(self.sum.load(Ordering::Relaxed));
        let mut min = f64::from_bits(self.min.load(Ordering::Relaxed));
        let mut max = f64::from_bits(self.max.load(Ordering::Relaxed));
        if let Some(shards) = self.shards.get() {
            shards.merge(&mut bucket_counts, &mut sum, &mut min, &mut max);
        }
        let any = bucket_counts.iter().any(|&c| c > 0);
        HistogramPoint {
            bounds: Arc::clone(&self.bounds),
            bucket_counts,
            sum,
            min: any.then_some(min),
            max: any.then_some(max),
            exemplars: lock(&self.exemplars).clone(),
        }
    }
}

/// The `metrics` facade recorder. Install it with
/// [`metrics::set_global_recorder`].
#[derive(Clone)]
pub struct MetricsRecorder {
    pub(crate) store: Arc<Store>,
}

impl Recorder for MetricsRecorder {
    fn describe_counter(&self, key: KeyName, unit: Option<Unit>, description: SharedString) {
        self.store.describe(key.as_str(), unit, &description);
    }

    fn describe_gauge(&self, key: KeyName, unit: Option<Unit>, description: SharedString) {
        self.store.describe(key.as_str(), unit, &description);
    }

    fn describe_histogram(&self, key: KeyName, unit: Option<Unit>, description: SharedString) {
        self.store.describe(key.as_str(), unit, &description);
    }

    fn register_counter(&self, key: &Key, metadata: &Metadata<'_>) -> Counter {
        match self.store.register(MetricKind::Counter, key, metadata) {
            Entry::Counter(c) => Counter::from_arc(c),
            _ => Counter::noop(),
        }
    }

    fn register_gauge(&self, key: &Key, metadata: &Metadata<'_>) -> Gauge {
        match self.store.register(MetricKind::Gauge, key, metadata) {
            Entry::Gauge(g) => Gauge::from_arc(g),
            _ => Gauge::noop(),
        }
    }

    fn register_histogram(&self, key: &Key, metadata: &Metadata<'_>) -> Histogram {
        match self.store.register(MetricKind::Histogram, key, metadata) {
            Entry::Histogram(h) => Histogram::from_arc(h),
            _ => Histogram::noop(),
        }
    }
}
