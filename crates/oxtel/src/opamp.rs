//! OpAMP, with the `opamp` feature: the client, started when an endpoint
//! is set, and the agent that applies a server's configuration to the
//! pipelines while the program runs. See `docs/opamp.md`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use oxtel_opamp::{Agent, Health, OpampClient, RemoteConfig};
use oxtel_sdk::logs::LoggerProvider;
use oxtel_sdk::metrics::{
    HistogramAggregation, MeterProvider, MetricExporter, MetricFamily, MetricKind, Temporality,
};
use oxtel_sdk::trace::{ExportError, ProcessorStats, Sampler, SamplerHandle, TracerProvider};
use oxtel_sdk::{KeyValue, Resource};
use tracing_core::{Level, LevelFilter};
use tracing_subscriber::filter::Targets;

use crate::filter::{LogFilter, Reloadable};

/// Where the OpAMP server is, and how to reach it.
pub(crate) struct Settings {
    endpoint: String,
    headers: Vec<(String, String)>,
    certificate: Option<PathBuf>,
    client_certificate: Option<PathBuf>,
    client_key: Option<PathBuf>,
}

impl Settings {
    /// `OXTEL_OPAMP_ENDPOINT`, else the program's endpoint; `None` with
    /// neither, and OpAMP stays off. Headers come from
    /// `OXTEL_OPAMP_HEADERS`, and TLS files from OTLP's general settings.
    pub(crate) fn from_env(programmed: Option<String>) -> Option<Settings> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let endpoint = var("OXTEL_OPAMP_ENDPOINT")
            .or(programmed.filter(|e| !e.trim().is_empty()))?
            .trim()
            .to_string();
        let file = |name: &str| var(name).map(|path| PathBuf::from(path.trim()));
        Some(Settings {
            endpoint,
            headers: var("OXTEL_OPAMP_HEADERS")
                .map(|h| oxtel_opamp::parse_headers(&h))
                .unwrap_or_default(),
            certificate: file("OTEL_EXPORTER_OTLP_CERTIFICATE"),
            client_certificate: file("OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE"),
            client_key: file("OTEL_EXPORTER_OTLP_CLIENT_KEY"),
        })
    }

    /// Start the client, reporting `resource`, with `agent` applying what
    /// the server sends.
    pub(crate) fn start(
        self,
        resource: Resource,
        agent: OxtelAgent,
    ) -> Result<OpampClient, String> {
        let websocket = self.endpoint.to_ascii_lowercase().starts_with("ws");
        if websocket && !cfg!(feature = "opamp-websocket") {
            return Err(
                "the OpAMP endpoint is a WebSocket (ws:// or wss://), which needs oxtel's \
                 `opamp-websocket` feature; use http:// or https:// without it"
                    .into(),
            );
        }
        let mut b = OpampClient::builder(self.endpoint)
            .with_headers(self.headers)
            .with_resource(resource);
        if let Some(ca) = self.certificate {
            b = b.with_certificate(ca);
        }
        match (self.client_certificate, self.client_key) {
            (Some(cert), Some(key)) => b = b.with_client_certificate(cert, key),
            (None, None) => {}
            (Some(_), None) => {
                return Err("OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE is set without \
                     OTEL_EXPORTER_OTLP_CLIENT_KEY"
                    .into());
            }
            (None, Some(_)) => {
                return Err("OTEL_EXPORTER_OTLP_CLIENT_KEY is set without \
                     OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE"
                    .into());
            }
        }
        b.start(agent).map_err(|e| e.to_string())
    }
}

/// What a remote configuration can change, as the builder set it up.
pub(crate) struct Controls {
    pub(crate) sampler: SamplerHandle,
    /// The trace layer's filter.
    pub(crate) trace_layer: Reloadable,
    /// The log layer's, when there's a log pipeline.
    pub(crate) log_layer: Option<Reloadable>,
    /// Local output's, when there's local output.
    pub(crate) local_layer: Option<Reloadable>,
    /// Whether the periodic metric exporters export.
    pub(crate) metrics_on: Arc<AtomicBool>,
    /// The targets the mappings read, opened to the trace layer unless the
    /// traces filter names them.
    pub(crate) mapping_targets: Vec<(&'static str, Level)>,
    /// The most verbose level the program's own layers want, for the bridge
    /// from the `log` crate.
    pub(crate) layers_level: LevelFilter,
    pub(crate) log_bridge: crate::builder::LogBridge,
}

/// The settings the program started with, which a setting a remote
/// configuration leaves out goes back to.
pub(crate) struct Initial {
    pub(crate) sampler: Sampler,
    pub(crate) traces: Targets,
    pub(crate) logs: Targets,
    /// Local output's own filter, if the program set one. Without one,
    /// local lines follow the logs filter, remote changes included.
    pub(crate) local: Option<Targets>,
}

/// The pipelines whose health is reported: those that export.
#[derive(Default)]
pub(crate) struct Pipelines {
    pub(crate) traces: Option<Arc<TracerProvider>>,
    pub(crate) metrics: Option<MeterProvider>,
    pub(crate) logs: Option<Arc<LoggerProvider>>,
}

/// The settings in force.
#[derive(Clone)]
struct InForce {
    sampler: Sampler,
    traces_filter: Targets,
    logs_filter: Targets,
    traces: bool,
    metrics: bool,
    logs: bool,
}

/// oxtel's side of OpAMP: applies a server's configuration to the
/// pipelines, and reports them.
pub(crate) struct OxtelAgent {
    controls: Controls,
    initial: Initial,
    pipelines: Pipelines,
    state: Mutex<State>,
}

struct State {
    in_force: InForce,
    /// Each pipeline's statistics at the last report: traces, metrics,
    /// logs.
    reported: [ProcessorStats; 3],
}

impl OxtelAgent {
    pub(crate) fn new(controls: Controls, initial: Initial, pipelines: Pipelines) -> Self {
        let in_force = InForce {
            sampler: initial.sampler.clone(),
            traces_filter: initial.traces.clone(),
            logs_filter: initial.logs.clone(),
            traces: true,
            metrics: true,
            logs: true,
        };
        OxtelAgent {
            controls,
            initial,
            pipelines,
            state: Mutex::new(State {
                in_force,
                reported: Default::default(),
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Put `settings` in force. Nothing here can fail.
    fn put_in_force(&self, settings: &InForce) {
        let c = &self.controls;
        c.sampler.set(if settings.traces {
            settings.sampler.clone()
        } else {
            // Spans keep their ids, for log lines, but none is recorded.
            Sampler::AlwaysOff
        });
        let traces = &settings.traces_filter;
        let mut trace_layer = traces.clone();
        for &(target, level) in &c.mapping_targets {
            if !traces.iter().any(|(t, _)| t == target) {
                trace_layer = trace_layer.with_target(target, level);
            }
        }
        c.trace_layer.set(LogFilter::both(trace_layer));
        let logs = if settings.logs {
            settings.logs_filter.clone()
        } else {
            // Enables nothing.
            Targets::new()
        };
        if let Some(layer) = &c.log_layer {
            layer.set(LogFilter {
                events: logs.clone(),
                spans: traces.clone(),
            });
        }
        let local = self
            .initial
            .local
            .clone()
            .unwrap_or_else(|| settings.logs_filter.clone());
        if let Some(layer) = &c.local_layer {
            layer.set(LogFilter {
                events: local.clone(),
                spans: traces.clone(),
            });
        }
        c.metrics_on.store(settings.metrics, Ordering::Relaxed);
        // Every callsite asks the filters again, and `tracing`'s maximum
        // level follows them.
        tracing_core::callsite::rebuild_interest_cache();
        let level = [&local, &logs, traces]
            .into_iter()
            .filter_map(
                <Targets as tracing_subscriber::layer::Filter<
                    tracing_subscriber::registry::Registry,
                >>::max_level_hint,
            )
            .fold(c.layers_level, LevelFilter::max);
        c.log_bridge.set(level);
    }
}

impl Agent for OxtelAgent {
    fn apply(&self, config: &RemoteConfig) -> Result<(), String> {
        // Everything is checked before anything changes.
        let filter = |key: &str, directives: &Option<String>, initial: &Targets| {
            directives.as_deref().map_or(Ok(initial.clone()), |d| {
                d.parse::<Targets>()
                    .map_err(|e| format!("`{key}` {d:?} doesn't parse: {e}"))
            })
        };
        let settings = InForce {
            sampler: config
                .sampler
                .clone()
                .unwrap_or_else(|| self.initial.sampler.clone()),
            traces_filter: filter("traces_filter", &config.traces_filter, &self.initial.traces)?,
            logs_filter: filter("logs_filter", &config.logs_filter, &self.initial.logs)?,
            traces: config.traces.unwrap_or(true),
            metrics: config.metrics.unwrap_or(true),
            logs: config.logs.unwrap_or(true),
        };
        let mut state = self.state();
        self.put_in_force(&settings);
        state.in_force = settings;
        Ok(())
    }

    fn effective(&self) -> RemoteConfig {
        let s = self.state().in_force.clone();
        let mut config = RemoteConfig::default();
        config.sampler = Some(s.sampler);
        config.traces_filter = Some(s.traces_filter.to_string());
        config.logs_filter = Some(s.logs_filter.to_string());
        config.traces = Some(s.traces);
        config.metrics = Some(s.metrics);
        config.logs = Some(s.logs);
        config
    }

    fn health(&self) -> Health {
        let mut state = self.state();
        let on = [
            state.in_force.traces,
            state.in_force.metrics,
            state.in_force.logs,
        ];
        let p = &self.pipelines;
        let now = [
            p.traces.as_ref().map(|t| t.stats()),
            p.metrics.as_ref().map(MeterProvider::stats),
            p.logs.as_ref().map(|l| l.stats()),
        ];
        let names = [
            ("traces", "spans"),
            ("metrics", "data points"),
            ("logs", "log records"),
        ];
        let mut health = Health::up().with_status("running");
        let mut failing = Vec::new();
        for (i, now) in now.into_iter().enumerate() {
            let Some(now) = now else { continue };
            let before = std::mem::replace(&mut state.reported[i], now);
            let (name, items) = names[i];
            let failed = now.export_failed.saturating_sub(before.export_failed);
            let exported = now.exported.saturating_sub(before.exported);
            // Some failures among successes are retries' business; failures
            // and nothing through is a pipeline down.
            let mut part = if failed > 0 && exported == 0 {
                let why = format!("{failed} {items} failed to export since the last report");
                failing.push(format!("{name}: {why}"));
                Health::down(why).with_status("failing")
            } else if on[i] {
                Health::up().with_status("exporting")
            } else {
                Health::up().with_status("off")
            };
            for (key, count) in [
                ("exported", now.exported),
                ("export_failed", now.export_failed),
                ("dropped", now.dropped),
            ] {
                part = part
                    .with_attribute(KeyValue::new(key, i64::try_from(count).unwrap_or(i64::MAX)));
            }
            health = health.with_component(name, part);
        }
        if !failing.is_empty() {
            health.healthy = false;
            health.last_error = failing.join("; ");
        }
        health
    }
}

/// A periodic metric exporter that OpAMP can turn off. Measurements keep
/// accumulating while it's off, so cumulative totals are right when it
/// comes back on.
pub(crate) struct Switched<E> {
    pub(crate) inner: E,
    pub(crate) on: Arc<AtomicBool>,
}

impl<E: MetricExporter> MetricExporter for Switched<E> {
    fn export(&self, metrics: &[MetricFamily], resource: &Resource) -> Result<(), ExportError> {
        if self.on.load(Ordering::Relaxed) {
            self.inner.export(metrics, resource)
        } else {
            Ok(())
        }
    }

    fn destination(&self) -> String {
        self.inner.destination()
    }

    fn shutdown(&self) -> Result<(), ExportError> {
        self.inner.shutdown()
    }

    fn temporality(&self, kind: MetricKind) -> Temporality {
        self.inner.temporality(kind)
    }

    fn histogram_aggregation(&self) -> HistogramAggregation {
        self.inner.histogram_aggregation()
    }
}

#[cfg(test)]
mod tests {
    use oxtel_sdk::metrics::InMemoryMetricExporter;

    use super::*;

    fn agent() -> (OxtelAgent, SamplerHandle, Arc<AtomicBool>, Reloadable) {
        let sampler = SamplerHandle::new(Sampler::AlwaysOn);
        let metrics_on = Arc::new(AtomicBool::new(true));
        let info: Targets = "info".parse().unwrap();
        let trace_layer = Reloadable::new(LogFilter::both(info.clone()));
        let controls = Controls {
            sampler: sampler.clone(),
            trace_layer: trace_layer.clone(),
            log_layer: None,
            local_layer: None,
            metrics_on: Arc::clone(&metrics_on),
            mapping_targets: vec![("sqlx::query", Level::DEBUG)],
            layers_level: LevelFilter::OFF,
            log_bridge: crate::builder::LogBridge::new(LevelFilter::INFO),
        };
        let initial = Initial {
            sampler: Sampler::AlwaysOn,
            traces: info.clone(),
            logs: info,
            local: None,
        };
        let agent = OxtelAgent::new(controls, initial, Pipelines::default());
        (agent, sampler, metrics_on, trace_layer)
    }

    fn config(document: &str) -> RemoteConfig {
        RemoteConfig::parse(document).unwrap()
    }

    #[test]
    fn signals_off_stop_sampling_and_metric_exports() {
        let (agent, sampler, metrics_on, _) = agent();
        agent
            .apply(&config(
                "sampler: traceidratio\nsampler_arg: 0.5\nsignals: { traces: false, metrics: false }\n",
            ))
            .unwrap();
        assert_eq!(sampler.get(), Sampler::AlwaysOff);
        assert!(!metrics_on.load(Ordering::Relaxed));
        // The sampler the server chose is reported, with traces off.
        let effective = agent.effective();
        assert_eq!(effective.sampler, Some(Sampler::TraceIdRatio(0.5)));
        assert_eq!(effective.traces, Some(false));
        assert_eq!(effective.metrics, Some(false));

        // Turned back on, the chosen sampler is in force.
        agent
            .apply(&config("sampler: traceidratio\nsampler_arg: 0.5\n"))
            .unwrap();
        assert_eq!(sampler.get(), Sampler::TraceIdRatio(0.5));
        assert!(metrics_on.load(Ordering::Relaxed));
    }

    #[test]
    fn the_mappings_targets_stay_open_unless_the_filter_names_them() {
        let (agent, _, _, trace_layer) = agent();
        agent.apply(&config("traces_filter: warn\n")).unwrap();
        assert_eq!(
            trace_layer.get().events.to_string(),
            "sqlx::query=debug,warn"
        );
        agent
            .apply(&config("traces_filter: warn,sqlx::query=off\n"))
            .unwrap();
        assert_eq!(trace_layer.get().events.to_string(), "sqlx::query=off,warn");
    }

    #[test]
    fn a_bad_filter_changes_nothing() {
        let (agent, sampler, _, _) = agent();
        let error = agent
            .apply(&config("sampler: always_off\nlogs_filter: \"=[\"\n"))
            .unwrap_err();
        assert!(
            error.starts_with("`logs_filter` \"=[\" doesn't parse"),
            "{error}"
        );
        assert_eq!(sampler.get(), Sampler::AlwaysOn);
        assert_eq!(agent.effective().sampler, Some(Sampler::AlwaysOn));
    }

    #[test]
    fn metrics_off_skips_exports_until_back_on() {
        let inner = InMemoryMetricExporter::default();
        let on = Arc::new(AtomicBool::new(true));
        let switched = Switched {
            inner: inner.clone(),
            on: Arc::clone(&on),
        };
        let resource = Resource::builder().without_env().build();
        switched.export(&[], &resource).unwrap();
        on.store(false, Ordering::Relaxed);
        switched.export(&[], &resource).unwrap();
        on.store(true, Ordering::Relaxed);
        switched.export(&[], &resource).unwrap();
        assert_eq!(inner.exports().len(), 2);
    }
}
