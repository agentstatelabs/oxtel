//! Head sampling: whether a new span is recorded and exported.

use std::cell::RefCell;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use crate::context::SpanContext;
use crate::id::TraceId;

/// Decides whether a new span is sampled.
#[derive(Clone, Debug, PartialEq)]
pub enum Sampler {
    /// Sample every span.
    AlwaysOn,
    /// Sample no span. Ids are still generated and propagated.
    AlwaysOff,
    /// Sample this fraction of traces, consistently: the same trace id gets
    /// the same decision in every service using the same ratio. It compares
    /// the trace id's 56 random bits with a threshold, as the
    /// specification's `TraceIdRatioBased` sampler does.
    TraceIdRatio(f64),
    /// Follow the parent's decision. For root spans, use the inner sampler.
    ParentBased(Box<Sampler>),
}

impl Default for Sampler {
    /// `parentbased_always_on`, the specification's default.
    fn default() -> Self {
        Sampler::ParentBased(Box::new(Sampler::AlwaysOn))
    }
}

impl Sampler {
    /// Whether a span in `trace_id`, with `parent` (if any), is sampled.
    pub fn should_sample(&self, parent: Option<&SpanContext>, trace_id: TraceId) -> bool {
        match self {
            Sampler::AlwaysOn => true,
            Sampler::AlwaysOff => false,
            Sampler::TraceIdRatio(ratio) => {
                let ratio = ratio.clamp(0.0, 1.0);
                if ratio >= 1.0 {
                    return true;
                }
                if ratio <= 0.0 {
                    return false;
                }
                // Reject when the randomness falls below (1 - ratio) * 2^56.
                let threshold = ((1.0 - ratio) * (1u64 << 56) as f64) as u64;
                trace_id.randomness() >= threshold
            }
            Sampler::ParentBased(root) => match parent {
                Some(parent) if parent.is_valid() => parent.is_sampled(),
                _ => root.should_sample(None, trace_id),
            },
        }
    }

    /// The sampler `OTEL_TRACES_SAMPLER` and `OTEL_TRACES_SAMPLER_ARG` name,
    /// or the default when they're unset or unrecognised.
    pub fn from_env() -> Self {
        let name = std::env::var("OTEL_TRACES_SAMPLER").unwrap_or_default();
        let arg = std::env::var("OTEL_TRACES_SAMPLER_ARG").ok();
        Self::from_name(&name, arg.as_deref()).unwrap_or_default()
    }

    /// The sampler with the specification's name, such as
    /// `parentbased_traceidratio`, and argument. A missing or invalid ratio
    /// means 1.0.
    pub fn from_name(name: &str, arg: Option<&str>) -> Option<Self> {
        let ratio = || {
            arg.and_then(|a| a.trim().parse::<f64>().ok())
                .filter(|r| (0.0..=1.0).contains(r))
                .unwrap_or(1.0)
        };
        Some(match name.trim() {
            "always_on" => Sampler::AlwaysOn,
            "always_off" => Sampler::AlwaysOff,
            "traceidratio" => Sampler::TraceIdRatio(ratio()),
            "parentbased_always_on" => Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
            "parentbased_always_off" => Sampler::ParentBased(Box::new(Sampler::AlwaysOff)),
            "parentbased_traceidratio" => {
                Sampler::ParentBased(Box::new(Sampler::TraceIdRatio(ratio())))
            }
            _ => return None,
        })
    }
}

/// A sampler that can be changed while the program runs, as remote
/// configuration does. Give a clone to
/// [`TracerProviderBuilder::with_sampler_handle`](crate::trace::TracerProviderBuilder::with_sampler_handle),
/// keep one, and [`set`](SamplerHandle::set) a new sampler whenever it
/// should change.
///
/// Spans started after a change use the new sampler, and spans already
/// started keep their decision. A provider built without a handle reads
/// its fixed sampler and pays nothing for this.
///
/// ```
/// use oxtel_sdk::trace::{Sampler, SamplerHandle, TracerProvider};
///
/// let sampler = SamplerHandle::new(Sampler::AlwaysOn);
/// let provider = TracerProvider::builder()
///     .with_sampler_handle(sampler.clone())
///     .build();
/// // Later, keep one trace in ten.
/// sampler.set(Sampler::TraceIdRatio(0.1));
/// assert_eq!(sampler.get(), Sampler::TraceIdRatio(0.1));
/// ```
#[derive(Clone)]
pub struct SamplerHandle {
    slot: Arc<Slot>,
}

struct Slot {
    /// Tells this handle's entry in a thread's cache from another's.
    id: u64,
    /// Goes up by one with each change. A thread whose cached copy is of
    /// an older version reads the new sampler once; until then, a span
    /// start reads this number and no lock.
    version: AtomicU64,
    current: RwLock<Arc<Sampler>>,
}

/// One thread's copy of the sampler it last read: the handle's id, the
/// version, and the sampler.
type Cached = Option<(u64, u64, Arc<Sampler>)>;

thread_local! {
    static CACHED: RefCell<Cached> = const { RefCell::new(None) };
}

impl SamplerHandle {
    /// A handle starting with `sampler`.
    pub fn new(sampler: Sampler) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        SamplerHandle {
            slot: Arc::new(Slot {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                version: AtomicU64::new(0),
                current: RwLock::new(Arc::new(sampler)),
            }),
        }
    }

    /// Use `sampler` for spans started from now on.
    pub fn set(&self, sampler: Sampler) {
        *self.slot.current.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(sampler);
        // After the new sampler is in place: a thread that sees the new
        // version reads the new sampler.
        self.slot.version.fetch_add(1, Ordering::Release);
    }

    /// The sampler in use now.
    pub fn get(&self) -> Sampler {
        Sampler::clone(&self.current())
    }

    fn current(&self) -> Arc<Sampler> {
        Arc::clone(&self.slot.current.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// The current sampler's decision. Reads this thread's cached copy
    /// unless the sampler has changed since.
    #[inline]
    pub(crate) fn should_sample(&self, parent: Option<&SpanContext>, trace_id: TraceId) -> bool {
        let version = self.slot.version.load(Ordering::Acquire);
        let cached = CACHED.try_with(|cached| {
            let mut cached = cached.borrow_mut();
            match &*cached {
                Some((id, v, sampler)) if *id == self.slot.id && *v == version => {
                    sampler.should_sample(parent, trace_id)
                }
                _ => {
                    let sampler = self.current();
                    let decision = sampler.should_sample(parent, trace_id);
                    *cached = Some((self.slot.id, version, sampler));
                    decision
                }
            }
        });
        // Only while this thread's locals are being destroyed.
        cached.unwrap_or_else(|_| self.current().should_sample(parent, trace_id))
    }
}

impl Default for SamplerHandle {
    /// A handle starting with the default sampler, `parentbased_always_on`.
    fn default() -> Self {
        SamplerHandle::new(Sampler::default())
    }
}

impl fmt::Debug for SamplerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SamplerHandle")
            .field(&*self.current())
            .finish()
    }
}

/// Where a provider's sampler comes from: fixed when it's built, or a
/// handle that can change it later.
pub(crate) enum SamplerSource {
    Fixed(Sampler),
    Handle(SamplerHandle),
}

impl SamplerSource {
    #[inline]
    pub(crate) fn should_sample(&self, parent: Option<&SpanContext>, trace_id: TraceId) -> bool {
        match self {
            SamplerSource::Fixed(sampler) => sampler.should_sample(parent, trace_id),
            SamplerSource::Handle(handle) => handle.should_sample(parent, trace_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::TraceFlags;
    use crate::id::SpanId;

    #[test]
    fn ratio_is_consistent_and_close_to_the_target() {
        let s = Sampler::TraceIdRatio(0.25);
        let n = 100_000;
        let mut sampled = 0;
        for _ in 0..n {
            let t = TraceId::random();
            let first = s.should_sample(None, t);
            assert_eq!(first, s.should_sample(None, t), "not consistent");
            sampled += first as usize;
        }
        let share = sampled as f64 / n as f64;
        assert!((0.24..0.26).contains(&share), "{share}");
    }

    #[test]
    fn parent_based_follows_the_parent() {
        let s = Sampler::default();
        let parent = |sampled| SpanContext {
            trace_id: TraceId::random(),
            span_id: SpanId::random(),
            flags: TraceFlags::default().with_sampled(sampled),
            ..Default::default()
        };
        assert!(s.should_sample(Some(&parent(true)), TraceId::random()));
        assert!(!s.should_sample(Some(&parent(false)), TraceId::random()));
        assert!(s.should_sample(None, TraceId::random()));
    }

    #[test]
    fn names_from_the_specification() {
        assert_eq!(
            Sampler::from_name("parentbased_traceidratio", Some("0.1")),
            Some(Sampler::ParentBased(Box::new(Sampler::TraceIdRatio(0.1))))
        );
        assert_eq!(
            Sampler::from_name("traceidratio", Some("7")),
            Some(Sampler::TraceIdRatio(1.0))
        );
        assert_eq!(Sampler::from_name("nonsense", None), None);
    }

    #[test]
    fn a_handle_changes_later_decisions() {
        let handle = SamplerHandle::new(Sampler::AlwaysOn);
        assert!(handle.should_sample(None, TraceId::random()));
        handle.set(Sampler::AlwaysOff);
        assert!(!handle.should_sample(None, TraceId::random()));
        assert_eq!(handle.get(), Sampler::AlwaysOff);
        handle.set(Sampler::AlwaysOn);
        assert!(handle.should_sample(None, TraceId::random()));
    }

    #[test]
    fn two_handles_on_one_thread_keep_their_own_samplers() {
        let on = SamplerHandle::new(Sampler::AlwaysOn);
        let off = SamplerHandle::new(Sampler::AlwaysOff);
        for _ in 0..3 {
            assert!(on.should_sample(None, TraceId::random()));
            assert!(!off.should_sample(None, TraceId::random()));
        }
    }

    #[test]
    fn other_threads_see_a_change_at_their_next_span() {
        let handle = SamplerHandle::new(Sampler::AlwaysOn);
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (done, result) = std::sync::mpsc::channel();
        let h = handle.clone();
        let thread = std::thread::spawn(move || {
            let before = h.should_sample(None, TraceId::random());
            wait.recv().unwrap();
            let after = h.should_sample(None, TraceId::random());
            done.send((before, after)).unwrap();
        });
        // Let the thread cache `AlwaysOn` first.
        std::thread::sleep(std::time::Duration::from_millis(20));
        handle.set(Sampler::AlwaysOff);
        go.send(()).unwrap();
        assert_eq!(result.recv().unwrap(), (true, false));
        thread.join().unwrap();
    }
}
