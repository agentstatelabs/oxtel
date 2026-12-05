//! The log layer's filter: events by the log directives, spans by the
//! trace directives. With OpAMP, a filter the server can change.

use tracing_core::subscriber::Interest;
use tracing_core::{LevelFilter, Metadata};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Context, Filter};

/// Lets through the events the log directives allow, and the spans the
/// trace directives allow. A log record finds its trace context through the
/// spans its layer sees, so it must see the same spans the trace layer
/// records: no fewer, or records would name an ancestor instead of their
/// span; no more, or the registry would keep spans nobody records.
#[derive(Clone, Debug)]
pub(crate) struct LogFilter {
    pub(crate) events: Targets,
    pub(crate) spans: Targets,
}

impl LogFilter {
    /// Spans and events by the same directives, as the trace layer has
    /// them.
    #[cfg_attr(not(feature = "opamp"), allow(dead_code))]
    pub(crate) fn both(directives: Targets) -> Self {
        LogFilter {
            events: directives.clone(),
            spans: directives,
        }
    }

    fn allows(&self, meta: &Metadata<'_>) -> bool {
        let directives = if meta.is_span() {
            &self.spans
        } else {
            &self.events
        };
        directives.would_enable(meta.target(), meta.level())
    }
}

impl<S> Filter<S> for LogFilter {
    fn enabled(&self, meta: &Metadata<'_>, _: &Context<'_, S>) -> bool {
        self.allows(meta)
    }

    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        self.interest(meta)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        self.hint()
    }
}

impl LogFilter {
    // Directives depend only on the target and level, so the answer for a
    // callsite never changes (until OpAMP replaces the filter, which
    // rebuilds every callsite's interest).
    fn interest(&self, meta: &Metadata<'_>) -> Interest {
        if self.allows(meta) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn hint(&self) -> Option<LevelFilter> {
        let events = <Targets as Filter<()>>::max_level_hint(&self.events)?;
        let spans = <Targets as Filter<()>>::max_level_hint(&self.spans)?;
        Some(events.max(spans))
    }
}

#[cfg(feature = "opamp")]
pub(crate) use reloadable::Reloadable;

#[cfg(feature = "opamp")]
mod reloadable {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, RwLock};

    use tracing_core::subscriber::Interest;
    use tracing_core::{LevelFilter, Metadata};
    use tracing_subscriber::layer::{Context, Filter};

    use super::LogFilter;

    /// A [`LogFilter`] that OpAMP can replace while the program runs.
    ///
    /// Each thread keeps the filter it last used, with its version, and
    /// rereads it only after a change: deciding an event costs one atomic
    /// load more than a fixed filter, with no lock and no shared write, as
    /// `tracing_subscriber::reload` would take on every span and event.
    #[derive(Clone)]
    pub(crate) struct Reloadable {
        slot: Arc<Slot>,
    }

    struct Slot {
        id: usize,
        version: AtomicU64,
        current: RwLock<Arc<LogFilter>>,
    }

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        /// Each filter's id, the version this thread last saw and the
        /// filter it was then.
        static SEEN: RefCell<Vec<(usize, u64, Arc<LogFilter>)>> = const { RefCell::new(Vec::new()) };
    }

    impl Reloadable {
        pub(crate) fn new(filter: LogFilter) -> Self {
            Reloadable {
                slot: Arc::new(Slot {
                    id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                    version: AtomicU64::new(0),
                    current: RwLock::new(Arc::new(filter)),
                }),
            }
        }

        /// Replace the filter. The caller rebuilds the callsites' interest
        /// once it has replaced all it means to.
        pub(crate) fn set(&self, filter: LogFilter) {
            *self.slot.current.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(filter);
            self.slot.version.fetch_add(1, Ordering::Release);
        }

        pub(crate) fn get(&self) -> Arc<LogFilter> {
            Arc::clone(&self.slot.current.read().unwrap_or_else(|e| e.into_inner()))
        }

        fn allows(&self, meta: &Metadata<'_>) -> bool {
            // The version first: a filter read after it is at least as new.
            let version = self.slot.version.load(Ordering::Acquire);
            let cached = SEEN.try_with(|seen| {
                let mut seen = seen.try_borrow_mut().ok()?;
                let i = match seen.iter().position(|(id, ..)| *id == self.slot.id) {
                    Some(i) => i,
                    None => {
                        // Filters live as long as the program's telemetry;
                        // only tests make many.
                        if seen.len() >= 16 {
                            seen.clear();
                        }
                        seen.push((self.slot.id, version, self.get()));
                        seen.len() - 1
                    }
                };
                if seen[i].1 != version {
                    seen[i] = (self.slot.id, version, self.get());
                }
                Some(seen[i].2.allows(meta))
            });
            match cached {
                Ok(Some(allowed)) => allowed,
                // While the thread ends, or re-entered.
                _ => self.get().allows(meta),
            }
        }
    }

    impl<S> Filter<S> for Reloadable {
        fn enabled(&self, meta: &Metadata<'_>, _: &Context<'_, S>) -> bool {
            self.allows(meta)
        }

        fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
            self.get().interest(meta)
        }

        fn max_level_hint(&self) -> Option<LevelFilter> {
            self.get().hint()
        }
    }
}
