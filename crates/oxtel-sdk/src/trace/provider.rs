//! The tracer provider: one trace pipeline, from layer to exporter.

use std::sync::Arc;

use crate::export::{BatchConfig, ExportError, ProcessorStats};
use crate::resource::Resource;
use crate::trace::data::SpanData;
use crate::trace::export::SpanExporter;
use crate::trace::layer::{Shared, SpanLimits, TraceLayer};
use crate::trace::mapping::EventMapping;
use crate::trace::processor::{
    BatchSpanProcessor, NoopSpanProcessor, SimpleSpanProcessor, SpanProcessor,
};
use crate::trace::sampler::{Sampler, SamplerHandle, SamplerSource};

/// One trace pipeline. Hand its [`layer`](TracerProvider::layer) to a
/// `tracing` subscriber, and keep the provider alive: dropping it flushes
/// and shuts the pipeline down.
pub struct TracerProvider {
    shared: Arc<Shared>,
}

impl TracerProvider {
    /// A builder. Without an exporter or processor, spans get ids, for log
    /// records and propagation, but nothing else: their names, fields and
    /// events aren't recorded, since nothing would read them.
    pub fn builder() -> TracerProviderBuilder {
        TracerProviderBuilder::default()
    }

    /// The layer to add to a `tracing` subscriber.
    pub fn layer(&self) -> TraceLayer {
        TraceLayer::new(Arc::clone(&self.shared))
    }

    /// Export everything that has ended so far, and wait for it.
    pub fn force_flush(&self) -> Result<(), ExportError> {
        self.shared.processor.force_flush()
    }

    /// Flush and stop. Later spans are dropped.
    pub fn shutdown(&self) -> Result<(), ExportError> {
        self.shared.processor.shutdown()
    }

    /// What happened to spans so far.
    pub fn stats(&self) -> ProcessorStats {
        self.shared.processor.stats()
    }
}

impl Drop for TracerProvider {
    fn drop(&mut self) {
        let _ = self.shared.processor.shutdown();
    }
}

enum ProcessorChoice {
    Simple(Box<dyn FnOnce(Resource) -> SimpleSpanProcessor>),
    Batch(Box<dyn FnOnce(Resource) -> BatchSpanProcessor>),
    Custom(Arc<dyn SpanProcessor>),
}

/// Builds a [`TracerProvider`].
pub struct TracerProviderBuilder {
    resource: Option<Resource>,
    sampler: Option<Sampler>,
    sampler_handle: Option<SamplerHandle>,
    limits: Option<SpanLimits>,
    span_events: bool,
    error_events_to_status: bool,
    processors: Vec<ProcessorChoice>,
    mappings: Vec<Arc<dyn EventMapping>>,
}

impl Default for TracerProviderBuilder {
    fn default() -> Self {
        TracerProviderBuilder {
            resource: None,
            sampler: None,
            sampler_handle: None,
            limits: None,
            span_events: true,
            error_events_to_status: true,
            processors: Vec::new(),
            mappings: Vec::new(),
        }
    }
}

impl TracerProviderBuilder {
    /// The resource. Default: [`Resource::from_env`].
    pub fn with_resource(mut self, resource: Resource) -> Self {
        self.resource = Some(resource);
        self
    }

    /// The sampler. Default: [`Sampler::from_env`].
    pub fn with_sampler(mut self, sampler: Sampler) -> Self {
        self.sampler = Some(sampler);
        self
    }

    /// Take the sampler from `handle`, so it can be changed while the
    /// program runs. This replaces [`with_sampler`](Self::with_sampler):
    /// the handle's sampler is the one used.
    pub fn with_sampler_handle(mut self, handle: SamplerHandle) -> Self {
        self.sampler_handle = Some(handle);
        self
    }

    /// Span limits. Default: [`SpanLimits::from_env`].
    pub fn with_span_limits(mut self, limits: SpanLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Whether `tracing` events inside a span become span events. Default:
    /// true.
    pub fn with_span_events(mut self, enabled: bool) -> Self {
        self.span_events = enabled;
        self
    }

    /// Whether an `error`-level event inside a span, such as the one
    /// `#[instrument(err)]` records, marks the span as failed when it
    /// doesn't set its status with `otel.status_code`, as
    /// tracing-opentelemetry does. Default: true.
    pub fn with_error_events_to_status(mut self, enabled: bool) -> Self {
        self.error_events_to_status = enabled;
        self
    }

    /// Export each span as it ends, on the ending thread. For tests and the
    /// console. Exporters and processors add up: each span goes to all of
    /// them.
    pub fn with_simple_exporter(mut self, exporter: impl SpanExporter) -> Self {
        self.processors
            .push(ProcessorChoice::Simple(Box::new(move |resource| {
                SimpleSpanProcessor::new(exporter, resource)
            })));
        self
    }

    /// Export in batches from a background thread, configured from the
    /// environment ([`BatchConfig::from_env`]).
    pub fn with_batch_exporter(self, exporter: impl SpanExporter) -> Self {
        self.with_batch_exporter_config(exporter, BatchConfig::from_env())
    }

    /// Export in batches with `config`.
    pub fn with_batch_exporter_config(
        mut self,
        exporter: impl SpanExporter,
        config: BatchConfig,
    ) -> Self {
        self.processors
            .push(ProcessorChoice::Batch(Box::new(move |resource| {
                BatchSpanProcessor::new(exporter, resource, config)
            })));
        self
    }

    /// Record a library's events as spans, after the fact; see
    /// [`EventMapping`]. Mappings are tried in the order they're added, and
    /// the first that recognises an event makes its span.
    pub fn with_event_mapping(mut self, mapping: impl EventMapping) -> Self {
        self.mappings.push(Arc::new(mapping));
        self
    }

    /// Use your own processor. It receives spans with no resource attached;
    /// give it one yourself.
    pub fn with_processor(mut self, processor: impl SpanProcessor) -> Self {
        self.processors
            .push(ProcessorChoice::Custom(Arc::new(processor)));
        self
    }

    /// The provider.
    pub fn build(self) -> TracerProvider {
        let resource = self.resource.unwrap_or_else(Resource::from_env);
        let mut processors: Vec<Arc<dyn SpanProcessor>> = self
            .processors
            .into_iter()
            .map(|choice| -> Arc<dyn SpanProcessor> {
                match choice {
                    ProcessorChoice::Simple(make) => Arc::new(make(resource.clone())),
                    ProcessorChoice::Batch(make) => Arc::new(make(resource.clone())),
                    ProcessorChoice::Custom(p) => p,
                }
            })
            .collect();
        let records = !processors.is_empty();
        let processor: Arc<dyn SpanProcessor> = match processors.len() {
            0 => Arc::new(NoopSpanProcessor),
            1 => processors.remove(0),
            _ => Arc::new(FanOut(processors)),
        };
        TracerProvider {
            shared: Arc::new(Shared {
                processor,
                records,
                sampler: match self.sampler_handle {
                    Some(handle) => SamplerSource::Handle(handle),
                    None => SamplerSource::Fixed(self.sampler.unwrap_or_else(Sampler::from_env)),
                },
                limits: self.limits.unwrap_or_else(SpanLimits::from_env),
                span_events: self.span_events,
                error_events_to_status: self.error_events_to_status,
                mappings: self.mappings,
            }),
        }
    }
}

/// Hands each span to several processors.
struct FanOut(Vec<Arc<dyn SpanProcessor>>);

impl SpanProcessor for FanOut {
    fn on_end(&self, item: SpanData) {
        if let Some((last, rest)) = self.0.split_last() {
            for p in rest {
                p.on_end(item.clone());
            }
            last.on_end(item);
        }
    }

    fn force_flush(&self) -> Result<(), ExportError> {
        self.0
            .iter()
            .map(|p| p.force_flush())
            .fold(Ok(()), Result::and)
    }

    fn shutdown(&self) -> Result<(), ExportError> {
        self.0
            .iter()
            .map(|p| p.shutdown())
            .fold(Ok(()), Result::and)
    }

    fn stats(&self) -> ProcessorStats {
        self.0
            .iter()
            .map(|p| p.stats())
            .fold(ProcessorStats::default(), |a, b| ProcessorStats {
                exported: a.exported + b.exported,
                export_failed: a.export_failed + b.export_failed,
                dropped: a.dropped + b.dropped,
            })
    }
}
