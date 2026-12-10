//! Assembling the pipelines from the environment and the program's own
//! choices.

use std::fmt;
use std::io::{IsTerminal, Write};
use std::time::Duration;

use oxtel_prometheus::{PrometheusExporter, PrometheusServer};
use oxtel_sdk::logs::{LocalFormat, LocalLayer, LoggerProvider, LoggerProviderBuilder};
use oxtel_sdk::metrics::{MeterProvider, MeterProviderBuilder, MetricsRecorder};
use oxtel_sdk::resource::Detector;
use oxtel_sdk::trace::{Sampler, TracerProvider, TracerProviderBuilder};
use oxtel_sdk::{KeyValue, Resource};
use tracing::Dispatch;
use tracing_core::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Filter, Layer, SubscriberExt};
use tracing_subscriber::registry::Registry;

use crate::config::{EnvConfig, Local, LocalEnv, LogOutput};
use crate::filter::LogFilter;
use crate::guard::Guard;
use crate::plan::{Plan, Proc, Programmed, Reader};
use crate::summary::{Dest, Kind, Summary};

type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync>;
type Hook<B> = Box<dyn FnOnce(B) -> B>;

/// Configures oxtel. Start with [`oxtel::builder`](crate::builder).
///
/// The standard `OTEL_*` variables choose the exporters, the resource, the
/// sampler, batching and limits. What's set here adds to them, or overrides
/// them where noted.
#[must_use = "a builder does nothing until `install` or `build`"]
pub struct Builder {
    default_service_name: Option<String>,
    attributes: Vec<KeyValue>,
    detectors: Vec<Box<dyn Detector>>,
    resource: Option<Resource>,
    sampler: Option<Sampler>,
    traces_filter: Option<String>,
    logs_filter: Option<String>,
    layers: Vec<BoxedLayer>,
    trace_hooks: Vec<Hook<TracerProviderBuilder>>,
    log_hooks: Vec<Hook<LoggerProviderBuilder>>,
    metric_hooks: Vec<Hook<MeterProviderBuilder>>,
    env_exporters: bool,
    pull_metrics: bool,
    prometheus: Option<String>,
    sdk_metrics: bool,
    shutdown_timeout: Duration,
    local: Local,
    local_output: LogOutput,
    local_filter: Option<String>,
    local_writer: Option<Box<dyn Write + Send>>,
    #[cfg(feature = "mappings")]
    mappings: Vec<std::sync::Arc<dyn oxtel_sdk::trace::EventMapping>>,
    #[cfg(feature = "mappings")]
    built_in_mappings: bool,
    #[cfg(feature = "opamp")]
    opamp: Option<String>,
}

impl Default for Builder {
    fn default() -> Self {
        Builder {
            default_service_name: None,
            attributes: Vec::new(),
            detectors: Vec::new(),
            resource: None,
            sampler: None,
            traces_filter: None,
            logs_filter: None,
            layers: Vec::new(),
            trace_hooks: Vec::new(),
            log_hooks: Vec::new(),
            metric_hooks: Vec::new(),
            env_exporters: true,
            pull_metrics: false,
            prometheus: None,
            sdk_metrics: false,
            shutdown_timeout: Duration::from_secs(5),
            local: Local::Auto,
            local_output: LogOutput::Stderr,
            local_filter: None,
            local_writer: None,
            #[cfg(feature = "mappings")]
            mappings: Vec::new(),
            #[cfg(feature = "mappings")]
            built_in_mappings: true,
            #[cfg(feature = "opamp")]
            opamp: None,
        }
    }
}

impl Builder {
    /// The service name, unless `OTEL_SERVICE_NAME` or
    /// `OTEL_RESOURCE_ATTRIBUTES` names one.
    pub fn with_default_service_name(mut self, name: impl Into<String>) -> Self {
        self.default_service_name = Some(name.into());
        self
    }

    /// A resource attribute, overriding the environment's.
    pub fn with_resource_attribute(mut self, attribute: KeyValue) -> Self {
        self.attributes.push(attribute);
        self
    }

    /// Detect more resource attributes, such as a cloud provider's, after
    /// the built-in detectors (which `OTEL_EXPERIMENTAL_RESOURCE_DETECTORS`
    /// chooses).
    pub fn with_resource_detector(mut self, detector: impl Detector + 'static) -> Self {
        self.detectors.push(Box::new(detector));
        self
    }

    /// Use exactly this resource, ignoring the environment, the detectors
    /// and the settings above.
    pub fn with_resource(mut self, resource: Resource) -> Self {
        self.resource = Some(resource);
        self
    }

    /// The sampler, overriding `OTEL_TRACES_SAMPLER`.
    pub fn with_sampler(mut self, sampler: Sampler) -> Self {
        self.sampler = Some(sampler);
        self
    }

    /// Which spans (and span events) to record, as directives like
    /// `info,my_app=debug,hyper=warn`. Default: `RUST_LOG`, or `info`.
    pub fn with_traces_filter(mut self, directives: impl Into<String>) -> Self {
        self.traces_filter = Some(directives.into());
        self
    }

    /// Which events to export as log records, in the same syntax. Default:
    /// `RUST_LOG`, or `info`.
    pub fn with_logs_filter(mut self, directives: impl Into<String>) -> Self {
        self.logs_filter = Some(directives.into());
        self
    }

    /// Add a `tracing` layer of your own, such as a formatter for local
    /// output. oxtel's filters don't apply to it; give it its own.
    pub fn with_layer(mut self, layer: impl Layer<Registry> + Send + Sync) -> Self {
        self.layers.push(layer.boxed());
        self
    }

    /// Customise the trace pipeline: add exporters or processors, set
    /// limits. Applied after the environment's exporters are added.
    pub fn with_traces(
        mut self,
        hook: impl FnOnce(TracerProviderBuilder) -> TracerProviderBuilder + 'static,
    ) -> Self {
        self.trace_hooks.push(Box::new(hook));
        self
    }

    /// Customise the log pipeline. With a hook, the pipeline exists even if
    /// `OTEL_LOGS_EXPORTER` is `none`.
    pub fn with_logs(
        mut self,
        hook: impl FnOnce(LoggerProviderBuilder) -> LoggerProviderBuilder + 'static,
    ) -> Self {
        self.log_hooks.push(Box::new(hook));
        self
    }

    /// Customise the metrics pipeline: add exporters, set buckets or the
    /// cardinality limit. With a hook, the pipeline exists even if
    /// `OTEL_METRICS_EXPORTER` is `none`.
    pub fn with_metrics(
        mut self,
        hook: impl FnOnce(MeterProviderBuilder) -> MeterProviderBuilder + 'static,
    ) -> Self {
        self.metric_hooks.push(Box::new(hook));
        self
    }

    /// Record a library's events as conventional spans and metrics (see
    /// [`mappings`](crate::mappings)), trying this before the built-in
    /// mappings: for example the sqlx mapping, told which database it's
    /// about.
    #[cfg(feature = "mappings")]
    pub fn with_mapping(mut self, mapping: impl oxtel_sdk::trace::EventMapping) -> Self {
        self.mappings.push(std::sync::Arc::new(mapping));
        self
    }

    /// Leave out the built-in [`mappings`](crate::mappings), as
    /// `OXTEL_MAPPINGS=none` does. Mappings added with
    /// [`with_mapping`](Builder::with_mapping) still apply.
    #[cfg(feature = "mappings")]
    pub fn without_mappings(mut self) -> Self {
        self.built_in_mappings = false;
        self
    }

    /// Ignore `OTEL_TRACES_EXPORTER`, `OTEL_METRICS_EXPORTER` and
    /// `OTEL_LOGS_EXPORTER`: export only where the hooks say.
    pub fn without_env_exporters(mut self) -> Self {
        self.env_exporters = false;
        self
    }

    /// Record metrics even when no exporter wants them, to serve
    /// `/metrics` yourself: [`Guard::prometheus_exporter`] renders them.
    pub fn with_pull_metrics(mut self) -> Self {
        self.pull_metrics = true;
        self
    }

    /// Serve metrics for Prometheus to scrape at `addr`, such as
    /// `localhost:9464` or, in a container, `0.0.0.0:9464`, from oxtel's
    /// built-in endpoint, as `OTEL_METRICS_EXPORTER=prometheus` does. A
    /// host name is served on every address it resolves to.
    ///
    /// This address wins over `OTEL_EXPORTER_PROMETHEUS_HOST` and
    /// `OTEL_EXPORTER_PROMETHEUS_PORT`, and over a configuration file's:
    /// one endpoint runs. [`Guard::prometheus_addrs`] says where.
    pub fn with_prometheus(mut self, addr: impl Into<String>) -> Self {
        self.prometheus = Some(addr.into());
        self
    }

    /// Record oxtel's own `otel.sdk.*` metrics (see
    /// [`oxtel_sdk::sdk_metrics`]). Default: off.
    pub fn with_sdk_metrics(mut self, enabled: bool) -> Self {
        self.sdk_metrics = enabled;
        self
    }

    /// Write local log lines in `format`: text for people, or flat or ECS
    /// JSON for log shippers. Without this, lines are text when they go to
    /// a terminal and flat JSON otherwise. `OXTEL_LOG_FORMAT` (`auto`,
    /// `text`, `json`, `ecs` or `none`) overrides it. Local output keeps
    /// working when `OTEL_SDK_DISABLED` turns the rest off.
    pub fn with_local_logs(mut self, format: LocalFormat) -> Self {
        self.local = Local::Format(format);
        self
    }

    /// Don't write log lines locally, unless `OXTEL_LOG_FORMAT` asks for
    /// them.
    pub fn without_local_logs(mut self) -> Self {
        self.local = Local::Off;
        self
    }

    /// Write local log lines to `output`. Default: standard error.
    /// `OXTEL_LOG_OUTPUT` (`stderr` or `stdout`) overrides it.
    pub fn with_local_logs_output(mut self, output: LogOutput) -> Self {
        self.local_output = output;
        self
    }

    /// Which events to write locally. Default: the log filter.
    pub fn with_local_logs_filter(mut self, directives: impl Into<String>) -> Self {
        self.local_filter = Some(directives.into());
        self
    }

    /// Write local log lines to `out` instead, as flat JSON unless a format
    /// is chosen. `OXTEL_LOG_OUTPUT` overrides it.
    pub fn with_local_logs_writer(mut self, out: impl Write + Send + 'static) -> Self {
        self.local_writer = Some(Box::new(out));
        self
    }

    /// Report to the OpAMP server at `endpoint`, such as
    /// `http://localhost:4320/v1/opamp`, and take sampling, filters and
    /// which signals are exported from it while the program runs. With the
    /// `opamp-websocket` feature, a `ws://` or `wss://` endpoint lets the
    /// server push a change at once; over HTTP the client asks every 30 s.
    ///
    /// `OXTEL_OPAMP_ENDPOINT` overrides it, and turns OpAMP on without it.
    /// `OXTEL_OPAMP_HEADERS` adds headers, and `https` and `wss` use OTLP's
    /// TLS files (`OTEL_EXPORTER_OTLP_CERTIFICATE` and the client
    /// certificate and key). The server can't change endpoints, headers or
    /// exporters. A server that can't be reached is tried again, and the
    /// log says so; telemetry carries on as configured.
    #[cfg(feature = "opamp")]
    pub fn with_opamp(mut self, endpoint: impl Into<String>) -> Self {
        self.opamp = Some(endpoint.into());
        self
    }

    /// How long dropping the guard waits for the pipelines to finish
    /// exporting. Default: 5 s.
    pub fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// Build the pipelines and install them: the global `tracing`
    /// subscriber, the global `metrics` recorder and, with the `log`
    /// feature, the bridge from the `log` crate. Keep the guard alive.
    pub fn install(self) -> Result<Guard, Error> {
        self.build()?.install()
    }

    /// Build the pipelines without installing anything, to install them
    /// yourself or use them in a test.
    ///
    /// With `OTEL_CONFIG_FILE` set (and the `config` feature), the
    /// pipelines come from that declarative configuration file, and the
    /// other `OTEL_*` variables are used only where the file substitutes
    /// them. A file that can't be read is an error.
    pub fn build(self) -> Result<Telemetry, Error> {
        oxtel_sdk::sdk_metrics::set_enabled(self.sdk_metrics);
        let programmed = Programmed {
            default_service_name: self.default_service_name,
            attributes: self.attributes,
            detectors: self.detectors,
            resource: self.resource,
            sampler: self.sampler,
        };
        let config_file = std::env::var("OTEL_CONFIG_FILE")
            .ok()
            .filter(|p| !p.trim().is_empty());
        let plan = match config_file.as_deref() {
            #[cfg(feature = "config")]
            Some(path) => {
                let parsed = oxtel_config::from_file(path.trim())
                    .map_err(|e| Error::Config(e.to_string()))?;
                let (local, local_warnings) = EnvConfig::local_from_env();
                let mut plan = Plan::from_config(parsed, programmed, local);
                plan.warnings.extend(local_warnings);
                plan
            }
            #[cfg(not(feature = "config"))]
            Some(_) => {
                let mut plan =
                    Plan::from_env(EnvConfig::from_env(), self.env_exporters, programmed);
                plan.warnings.push(
                    "OTEL_CONFIG_FILE needs oxtel's `config` feature; using the environment".into(),
                );
                plan
            }
            None => Plan::from_env(EnvConfig::from_env(), self.env_exporters, programmed),
        };
        let Plan {
            disabled,
            resource,
            trace_context,
            sampler,
            span_limits,
            log_limits,
            span_processors,
            log_processors,
            readers,
            exemplar_filter,
            cardinality_limit,
            views,
            local: env_local,
            mut warnings,
        } = plan;

        #[cfg_attr(not(feature = "opamp"), allow(unused_mut))]
        let mut local_out =
            local_output(env_local, self.local, self.local_output, self.local_writer);
        let mut summary = Summary {
            #[cfg(feature = "config")]
            config_file: config_file.map(|p| p.trim().to_string()),
            local: local_out.as_ref().map(|(format, _, place)| {
                let format = match format {
                    LocalFormat::Text => "text",
                    LocalFormat::Json => "JSON",
                    LocalFormat::Ecs => "ECS JSON",
                };
                format!("{place}, as {format}")
            }),
            disabled,
            ..Summary::default()
        };
        // Local lines without a filter of their own follow the logs filter,
        // OpAMP's changes to it included.
        #[cfg(feature = "opamp")]
        let local_is_its_own = self.local_filter.is_some();
        let local_directives = directives(
            "local logs",
            self.local_filter.or_else(|| self.logs_filter.clone()),
            &mut warnings,
        );
        if disabled {
            let log_level = log_level(&[&local_directives], &self.layers);
            let mut layers: Vec<BoxedLayer> = Vec::new();
            layers.extend(local_out.map(|(format, out, _)| {
                LocalLayer::new(format)
                    .with_resource(&resource)
                    .with_writer(out)
                    .with_filter(LogFilter {
                        events: local_directives.clone(),
                        spans: local_directives,
                    })
                    .boxed()
            }));
            layers.extend(self.layers);
            return Ok(Telemetry {
                dispatch: Dispatch::new(tracing_subscriber::registry().with(layers)),
                recorder: None,
                guard: Guard {
                    traces: None,
                    logs: None,
                    metrics: None,
                    prometheus: None,
                    #[cfg(feature = "opamp")]
                    opamp: None,
                    timeout: self.shutdown_timeout,
                    summary: summary.line(),
                },
                warnings,
                trace_context: false,
                log_bridge: LogBridge::new(log_level),
            });
        }

        #[cfg(feature = "opamp")]
        let opamp = crate::opamp::Settings::from_env(self.opamp);
        // The most verbose level the program's own layers want.
        #[cfg_attr(not(feature = "opamp"), allow(unused_variables))]
        let layers_level = log_level(&[], &self.layers);
        let traces_directives = directives("traces", self.traces_filter, &mut warnings);
        let logs_directives = directives("logs", self.logs_filter, &mut warnings);
        // Before mappings open their libraries' events to the trace layer:
        // that shouldn't send every `log` record through the bridge.
        let log_bridge = LogBridge::new(log_level(
            &[&local_directives, &logs_directives, &traces_directives],
            &self.layers,
        ));
        #[cfg(feature = "mappings")]
        let mappings = {
            let mut mappings = self.mappings;
            if self.built_in_mappings && mappings_from_env(&mut warnings) {
                mappings.extend(crate::mappings::built_in());
            }
            mappings
        };
        // The trace layer's filter, letting through the events the mappings
        // read unless the directives name their targets.
        #[allow(unused_mut)]
        let mut mapping_targets: Vec<(&'static str, tracing::Level)> = Vec::new();
        #[cfg(feature = "mappings")]
        for mapping in &mappings {
            mapping_targets.extend_from_slice(mapping.targets());
        }
        let mut trace_layer_directives = traces_directives.clone();
        for &(target, level) in &mapping_targets {
            if !traces_directives.iter().any(|(t, _)| t == target) {
                trace_layer_directives = trace_layer_directives.with_target(target, level);
            }
        }
        // What OpAMP can change: the sampler, the filters, and whether
        // periodic metric exporters export.
        #[cfg(feature = "opamp")]
        let sampler_handle = opamp
            .as_ref()
            .map(|_| oxtel_sdk::trace::SamplerHandle::new(sampler.clone().unwrap_or_default()));
        #[cfg(feature = "opamp")]
        let metrics_on = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));

        let dests = |procs: &[Proc], kind, hooks: bool| {
            let mut dests: Vec<Dest> = procs.iter().map(|p| Dest::of_proc(p, kind)).collect();
            if hooks {
                dests.push(Dest::Program);
            }
            dests
        };
        summary.traces = dests(&span_processors, Kind::Traces, !self.trace_hooks.is_empty());
        summary.logs = dests(&log_processors, Kind::Logs, !self.log_hooks.is_empty());
        summary.metrics = readers
            .iter()
            .filter_map(|r| match r {
                Reader::Periodic(sink, _) => Some(Dest::of_sink(sink, Kind::Metrics)),
                Reader::Prometheus { .. } => None,
            })
            .collect();
        if !self.metric_hooks.is_empty() {
            summary.metrics.push(Dest::Program);
        }
        if self.pull_metrics {
            summary.metrics.push(Dest::Pull);
        }

        let logs = (!log_processors.is_empty() || !self.log_hooks.is_empty()).then(|| {
            let mut b = LoggerProvider::builder().with_resource(resource.clone());
            if let Some(limits) = log_limits {
                b = b.with_limits(limits);
            }
            for p in log_processors {
                b = match p {
                    Proc::Batch(sink, config) => b.with_batch_exporter_config(sink, config),
                    Proc::Simple(sink) => b.with_simple_exporter(sink),
                };
            }
            for hook in self.log_hooks {
                b = hook(b);
            }
            b.build()
        });

        // Events become log records when there's a log pipeline, and span
        // events when there isn't, so they aren't lost. With no span
        // exporter either, there's nowhere for span events to go.
        let spans_go_somewhere = !span_processors.is_empty() || !self.trace_hooks.is_empty();
        let mut b = TracerProvider::builder()
            .with_resource(resource.clone())
            .with_span_events(logs.is_none() && spans_go_somewhere);
        #[cfg(feature = "opamp")]
        let initial_sampler = sampler.clone().unwrap_or_default();
        if let Some(sampler) = sampler {
            b = b.with_sampler(sampler);
        }
        #[cfg(feature = "opamp")]
        if let Some(handle) = &sampler_handle {
            b = b.with_sampler_handle(handle.clone());
        }
        if let Some(limits) = span_limits {
            b = b.with_span_limits(limits);
        }
        for p in span_processors {
            b = match p {
                Proc::Batch(sink, config) => b.with_batch_exporter_config(sink, config),
                Proc::Simple(sink) => b.with_simple_exporter(sink),
            };
        }
        #[cfg(feature = "mappings")]
        for mapping in mappings {
            b = b.with_event_mapping(mapping);
        }
        for hook in self.trace_hooks {
            b = hook(b);
        }
        let traces = b.build();

        let mut prometheus = None;
        let programmed_endpoint = self.prometheus;
        let metrics = (!readers.is_empty()
            || !self.metric_hooks.is_empty()
            || self.pull_metrics
            || programmed_endpoint.is_some())
        .then(|| {
            let mut b = MeterProvider::builder().with_resource(resource.clone());
            if let Some(filter) = exemplar_filter {
                b = b.with_exemplar_filter(filter);
            }
            if let Some(limit) = cardinality_limit {
                b = b.with_cardinality_limit(limit);
            }
            for view in views {
                b = b.with_view(view);
            }
            let mut pull = Vec::new();
            for reader in readers {
                match reader {
                    #[cfg(feature = "opamp")]
                    Reader::Periodic(sink, config) if opamp.is_some() => {
                        let on = std::sync::Arc::clone(&metrics_on);
                        let switched = crate::opamp::Switched { inner: sink, on };
                        b = b.with_periodic_exporter_config(switched, config);
                    }
                    Reader::Periodic(sink, config) => {
                        b = b.with_periodic_exporter_config(sink, config);
                    }
                    Reader::Prometheus { addr, options } => pull.push((addr, options)),
                }
            }
            for hook in self.metric_hooks {
                b = hook(b);
            }
            let meters = b.build();
            // One endpoint: at the program's address if it gave one,
            // with the environment's or file's options if they ask too.
            let endpoint = pull.into_iter().next();
            let endpoint = match programmed_endpoint {
                Some(addr) => Some((addr, endpoint.map(|(_, o)| o).unwrap_or_default())),
                None => endpoint,
            };
            if let Some((addr, options)) = endpoint {
                let exporter =
                    PrometheusExporter::new(meters.clone(), resource.clone()).with_options(options);
                match PrometheusServer::serve(addr.as_str(), exporter) {
                    Ok(server) => prometheus = Some(server),
                    Err(e) => {
                        warnings.push(format!("couldn't serve Prometheus metrics on {addr}: {e}"))
                    }
                }
            }
            meters
        });
        if let Some(server) = &prometheus {
            summary
                .metrics
                .push(Dest::Prometheus(server.local_addrs().to_vec()));
        }
        let grpc_port = [&summary.traces, &summary.metrics, &summary.logs]
            .into_iter()
            .flatten()
            .find(|d| d.uses_the_grpc_port());
        if let Some(Dest::Exporter(destination)) = grpc_port {
            let fix = if crate::config::grpc_available() {
                "set OTEL_EXPORTER_OTLP_PROTOCOL=grpc, or use port 4318 for OTLP over HTTP"
            } else {
                "OTLP over HTTP is usually on port 4318, and gRPC needs oxtel's `grpc` feature"
            };
            warnings.push(format!(
                "{destination} sends OTLP over HTTP to port 4317, where collectors take OTLP \
                 over gRPC; {fix}"
            ));
        }

        let log_filter = LogFilter {
            events: logs_directives.clone(),
            spans: traces_directives.clone(),
        };
        let local_filter = LogFilter {
            events: local_directives.clone(),
            spans: traces_directives.clone(),
        };
        let mut layers: Vec<BoxedLayer> = Vec::new();
        #[cfg(feature = "opamp")]
        let opamp = match (opamp, sampler_handle) {
            (Some(settings), Some(sampler)) => {
                // Filters OpAMP can replace, for the layers that exist.
                let trace_layer =
                    crate::filter::Reloadable::new(LogFilter::both(trace_layer_directives.clone()));
                layers.push(traces.layer().with_filter(trace_layer.clone()).boxed());
                let log_layer = logs.as_ref().map(|logs| {
                    let filter = crate::filter::Reloadable::new(log_filter.clone());
                    layers.push(logs.layer().with_filter(filter.clone()).boxed());
                    filter
                });
                let local_layer = local_out.take().map(|(format, out, _)| {
                    let filter = crate::filter::Reloadable::new(local_filter.clone());
                    layers.push(
                        LocalLayer::new(format)
                            .with_resource(&resource)
                            .with_writer(out)
                            .with_filter(filter.clone())
                            .boxed(),
                    );
                    filter
                });
                let controls = crate::opamp::Controls {
                    sampler,
                    trace_layer,
                    log_layer,
                    local_layer,
                    metrics_on,
                    mapping_targets,
                    layers_level,
                    log_bridge: log_bridge.clone(),
                };
                let initial = crate::opamp::Initial {
                    sampler: initial_sampler,
                    traces: traces_directives.clone(),
                    logs: logs_directives.clone(),
                    local: local_is_its_own.then(|| local_directives.clone()),
                };
                Some((settings, controls, initial))
            }
            _ => None,
        };
        // Without OpAMP, filters that never change.
        if layers.is_empty() {
            layers.push(traces.layer().with_filter(trace_layer_directives).boxed());
            if let Some(logs) = &logs {
                layers.push(logs.layer().with_filter(log_filter).boxed());
            }
            layers.extend(local_out.map(|(format, out, _)| {
                LocalLayer::new(format)
                    .with_resource(&resource)
                    .with_writer(out)
                    .with_filter(local_filter)
                    .boxed()
            }));
        }
        layers.extend(self.layers);
        let traces = std::sync::Arc::new(traces);
        let logs = logs.map(std::sync::Arc::new);
        #[cfg(feature = "opamp")]
        let opamp = opamp.and_then(|(settings, controls, initial)| {
            let pipelines = crate::opamp::Pipelines {
                traces: spans_go_somewhere.then(|| std::sync::Arc::clone(&traces)),
                // Periodic exporters', which a scrape endpoint doesn't have.
                metrics: metrics.clone().filter(|_| {
                    summary
                        .metrics
                        .iter()
                        .any(|d| matches!(d, Dest::Exporter(_) | Dest::Program))
                }),
                logs: logs.clone(),
            };
            let agent = crate::opamp::OxtelAgent::new(controls, initial, pipelines);
            match settings.start(resource.clone(), agent) {
                Ok(client) => {
                    summary.opamp = Some(client.endpoint().to_string());
                    Some(client)
                }
                Err(e) => {
                    warnings.push(format!("OpAMP is off: {e}"));
                    None
                }
            }
        });
        Ok(Telemetry {
            dispatch: Dispatch::new(tracing_subscriber::registry().with(layers)),
            recorder: metrics.as_ref().map(MeterProvider::recorder),
            guard: Guard {
                traces: Some(traces),
                logs,
                metrics,
                prometheus,
                #[cfg(feature = "opamp")]
                opamp,
                timeout: self.shutdown_timeout,
                summary: summary.line(),
            },
            warnings,
            trace_context,
            log_bridge,
        })
    }
}

/// The format and destination of local log lines, or `None` for none.
/// The environment's choices win over the program's; `auto` means text
/// for a terminal and flat JSON for anything else.
fn local_output(
    env: LocalEnv,
    programmed: Local,
    output: LogOutput,
    writer: Option<Box<dyn Write + Send>>,
) -> Option<(LocalFormat, Box<dyn Write + Send>, &'static str)> {
    type Out = (Box<dyn Write + Send>, bool, &'static str);
    let stream = |output| -> Out {
        match output {
            LogOutput::Stderr => (
                Box::new(std::io::stderr()),
                std::io::stderr().is_terminal(),
                "standard error",
            ),
            LogOutput::Stdout => (
                Box::new(std::io::stdout()),
                std::io::stdout().is_terminal(),
                "standard output",
            ),
        }
    };
    let (out, terminal, place) = match (env.output, writer) {
        (Some(output), _) => stream(output),
        (None, Some(writer)) => (writer, false, "the program's writer"),
        (None, None) => stream(output),
    };
    let format = match env.format.unwrap_or(programmed) {
        Local::Off => return None,
        Local::Format(format) => format,
        Local::Auto if terminal => LocalFormat::Text,
        Local::Auto => LocalFormat::Json,
    };
    Some((format, out, place))
}

/// `explicit` directives, else `RUST_LOG`, else `info`. Directives that
/// don't parse are reported and replaced by `info`.
fn directives(signal: &str, explicit: Option<String>, warnings: &mut Vec<String>) -> Targets {
    let source = explicit
        .or_else(|| std::env::var("RUST_LOG").ok())
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| "info".into());
    source.parse().unwrap_or_else(|e| {
        warnings.push(format!(
            "the {signal} filter {source:?} doesn't parse ({e}); using `info`"
        ));
        "info".parse().expect("`info` parses")
    })
}

/// The most verbose level any of `directives` or `layers` enables: the
/// level the bridge from the `log` crate forwards.
#[cfg_attr(not(feature = "log"), allow(dead_code))]
fn log_level(directives: &[&Targets], layers: &[BoxedLayer]) -> LevelFilter {
    let from_directives = directives
        .iter()
        .filter_map(|t| <Targets as Filter<Registry>>::max_level_hint(t));
    // A layer without a hint may want anything.
    let from_layers = layers
        .iter()
        .map(|l| l.max_level_hint().unwrap_or(LevelFilter::TRACE));
    from_directives
        .chain(from_layers)
        .max()
        .unwrap_or(LevelFilter::OFF)
}

/// The `log` crate's level for `level`.
#[cfg(feature = "log")]
fn log_filter(level: LevelFilter) -> tracing_log::log::LevelFilter {
    match level.into_level() {
        Some(tracing::Level::TRACE) => tracing_log::log::LevelFilter::Trace,
        Some(tracing::Level::DEBUG) => tracing_log::log::LevelFilter::Debug,
        Some(tracing::Level::INFO) => tracing_log::log::LevelFilter::Info,
        Some(tracing::Level::WARN) => tracing_log::log::LevelFilter::Warn,
        Some(tracing::Level::ERROR) => tracing_log::log::LevelFilter::Error,
        None => tracing_log::log::LevelFilter::Off,
    }
}

/// The most verbose level the bridge from the `log` crate forwards, which
/// OpAMP changes with the filters, and whether oxtel installed the bridge.
/// A change before [`Telemetry::install`] is the level it installs with.
#[derive(Clone)]
pub(crate) struct LogBridge(std::sync::Arc<std::sync::Mutex<(LevelFilter, bool)>>);

impl LogBridge {
    pub(crate) fn new(level: LevelFilter) -> Self {
        LogBridge(std::sync::Arc::new(std::sync::Mutex::new((level, false))))
    }

    #[cfg_attr(not(feature = "log"), allow(dead_code))]
    fn lock(&self) -> std::sync::MutexGuard<'_, (LevelFilter, bool)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Install the bridge, unless another `log` logger is installed.
    #[cfg(feature = "log")]
    fn install(&self) -> bool {
        let mut state = self.lock();
        state.1 = tracing_log::LogTracer::builder()
            .with_max_level(log_filter(state.0))
            .init()
            .is_ok();
        state.1
    }

    /// Forward records up to `level` from now on.
    #[cfg(feature = "opamp")]
    pub(crate) fn set(&self, level: LevelFilter) {
        let mut state = self.lock();
        state.0 = level;
        #[cfg(feature = "log")]
        if state.1 {
            tracing_log::log::set_max_level(log_filter(level));
        }
    }
}

/// Whether `OXTEL_MAPPINGS` leaves the built-in mappings on: `all` (the
/// default) or `none`.
#[cfg(feature = "mappings")]
fn mappings_from_env(warnings: &mut Vec<String>) -> bool {
    match std::env::var("OXTEL_MAPPINGS") {
        Err(_) => true,
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "" | "all" => true,
            "none" => false,
            other => {
                warnings.push(format!(
                    "OXTEL_MAPPINGS={other:?} isn't `all` or `none`; using `all`"
                ));
                true
            }
        },
    }
}

/// Pipelines built but not yet installed. See [`Builder::build`].
pub struct Telemetry {
    dispatch: Dispatch,
    recorder: Option<MetricsRecorder>,
    guard: Guard,
    warnings: Vec<String>,
    trace_context: bool,
    #[cfg_attr(not(feature = "log"), allow(dead_code))]
    log_bridge: LogBridge,
}

impl Telemetry {
    /// The `tracing` dispatcher carrying oxtel's layers, and yours.
    pub fn dispatch(&self) -> &Dispatch {
        &self.dispatch
    }

    /// The `metrics` recorder, if a metrics pipeline exists.
    pub fn recorder(&self) -> Option<&MetricsRecorder> {
        self.recorder.as_ref()
    }

    /// The guard.
    pub fn guard(&self) -> &Guard {
        &self.guard
    }

    /// What was set up, in one line of plain words: where log lines go, and
    /// where traces, metrics and logs are sent. [`install`](Telemetry::install)
    /// logs it, at `info` with the target `oxtel`.
    pub fn summary(&self) -> &str {
        self.guard.summary()
    }

    /// Configuration oxtel couldn't honour, such as an unsupported
    /// exporter. [`install`](Telemetry::install) logs these as warnings.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Keep only the guard, dropping the dispatcher and recorder.
    pub fn into_guard(self) -> Guard {
        self.guard
    }

    /// Install the dispatcher and recorder globally, and the bridge from the
    /// `log` crate with the `log` feature; then log the
    /// [summary](Telemetry::summary) and the warnings.
    pub fn install(self) -> Result<Guard, Error> {
        tracing::dispatcher::set_global_default(self.dispatch)
            .map_err(|_| Error::SubscriberAlreadySet)?;
        if let Some(recorder) = self.recorder {
            metrics::set_global_recorder(recorder).map_err(|_| Error::RecorderAlreadySet)?;
        }
        #[cfg(feature = "log")]
        {
            if !self.log_bridge.install() {
                tracing::warn!(
                    target: "oxtel",
                    "another `log` logger is installed; records from the `log` crate won't reach oxtel"
                );
            }
        }
        crate::propagation::set_trace_context(self.trace_context);
        tracing::info!(target: "oxtel", "{}", self.guard.summary());
        for warning in &self.warnings {
            tracing::warn!(target: "oxtel", "{warning}");
        }
        Ok(self.guard)
    }
}

/// Why oxtel couldn't be set up.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// A global `tracing` subscriber was already installed.
    SubscriberAlreadySet,
    /// A global `metrics` recorder was already installed.
    RecorderAlreadySet,
    /// The configuration file `OTEL_CONFIG_FILE` names couldn't be read.
    Config(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::SubscriberAlreadySet => {
                f.write_str("a global tracing subscriber is already installed")
            }
            Error::RecorderAlreadySet => {
                f.write_str("a global metrics recorder is already installed")
            }
            Error::Config(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets(directives: &str) -> Targets {
        directives.parse().unwrap()
    }

    #[test]
    fn the_log_bridge_forwards_what_the_directives_ask_for() {
        let info = targets("info");
        let mixed = targets("warn,my_app=debug");
        assert_eq!(log_level(&[&info], &[]), LevelFilter::INFO);
        assert_eq!(log_level(&[&info, &mixed], &[]), LevelFilter::DEBUG);
        // A layer of the program's own, without a hint, may want anything.
        let layer: BoxedLayer = tracing_subscriber::fmt::layer().boxed();
        assert_eq!(log_level(&[&info], &[layer]), LevelFilter::TRACE);
    }

    #[cfg(feature = "mappings")]
    #[test]
    fn mappings_open_their_targets_to_the_trace_layer_only() {
        // `build` works the bridge's level out before a mapping adds
        // `sqlx::query=debug` to the trace layer's directives, so a program
        // at `info` doesn't forward every `log::debug!` record.
        let traces = targets("info");
        let level = log_level(&[&traces], &[]);
        let opened = traces
            .clone()
            .with_target("sqlx::query", tracing::Level::DEBUG);
        assert_eq!(level, LevelFilter::INFO);
        assert_eq!(
            <Targets as Filter<Registry>>::max_level_hint(&opened),
            Some(LevelFilter::DEBUG)
        );
    }
}
