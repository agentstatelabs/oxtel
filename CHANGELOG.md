# Changelog

All notable changes to oxtel are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/) from 1.0.

## [Unreleased]

## [0.4.3] - 2026-12-10

Remote configuration over OpAMP, from a new crate, `oxtel-opamp`, and oxtel's `opamp` feature; resource detectors for AWS, Google Cloud and Azure; and contended counters and histograms that stay fast when threads collide. All but the last are off unless asked for.

Coming from 0.4.2, no code needs to change, but two behaviours do. A span with an `error`-level event inside it now ends as failed, so error rates built on span status can rise; a tracer provider you build yourself can keep the old behaviour, with `TracerProviderBuilder::with_error_events_to_status(false)`. And the built-in Prometheus endpoint now listens on every address its host resolves to.

### Added
- **`Builder::with_prometheus(addr)` turns on the built-in Prometheus endpoint from the program,** as `OTEL_METRICS_EXPORTER=prometheus` does from the environment. Its address wins over `OTEL_EXPORTER_PROMETHEUS_HOST` and `_PORT` and a configuration file's, and one endpoint runs.
- **`Guard::prometheus_exporter()` renders the metrics pipeline for Prometheus,** to serve `/metrics` from a server of your own (with `oxtel_tower::MetricsService`, say), in place of `meter_provider().unwrap()` and `PrometheusExporter::new(meters.clone(), meters.resource().clone())`. `PrometheusExporter::for_provider(&meters)` does the same from a meter provider.
- **`Guard::prometheus_addrs()` and `PrometheusServer::local_addrs()`** list every address the endpoint listens on. `prometheus_addr()` and `local_addr()` still return the first.
- **`TracerProviderBuilder::with_error_events_to_status(false)`** keeps error events from marking spans as failed; see below.
- **Cloud resource detectors for AWS, Google Cloud and Azure,** named `aws`, `gcp` and `azure` in `OTEL_EXPERIMENTAL_RESOURCE_DETECTORS` or a configuration file's detectors, or added with `with_detector(AwsDetector::default())` and the like. Each asks its provider's instance metadata service for `cloud.provider`, `cloud.platform`, `cloud.region`, `cloud.availability_zone` (AWS and Google), `cloud.account.id`, `cloud.resource_id` (Azure), `host.id`, `host.name` and `host.type`, plus `host.image.id` on AWS. The platform is EC2, Compute Engine or an Azure VM, or EKS, GKE or AKS inside Kubernetes. They're off unless named, since they use the network, and each gives up after 500 ms, finding nothing, off its cloud. AWS uses IMDSv2 tokens.
- **`SamplerHandle` changes the sampler while the program runs.** Build the tracer provider with `with_sampler_handle(handle.clone())` and call `handle.set(sampler)`: spans started afterwards use the new sampler, and spans already started keep their decision. Each thread rereads the sampler only after a change. A provider built without a handle is unchanged and pays nothing. OpAMP's remote configuration uses it.
- **`oxtel-opamp`, an OpAMP client** (docs/opamp.md). It reports what the program is (the resource, with the `service.*` attributes identifying it and `service.instance.id` as the instance uid), its health, the settings in force and how the last remote configuration went. It takes from the server a document setting the sampler, the trace and log filters and which signals are exported, applied all or nothing through an `Agent` the program implements. It speaks plain HTTP, polling at each heartbeat, and with the `websocket` feature a WebSocket the server can push a new configuration down at once (one new dependency, `tungstenite`, with its TLS features off; `wss` uses the same rustls as `https`). It runs on one thread, with no async runtime, retries with backoff, honours an overloaded server's `Retry-After`, and says goodbye on shutdown. Endpoints, headers and credentials can't be changed remotely. oxtel's `opamp` feature uses it; a program that builds its own pipelines can implement `Agent` itself.
- **OpAMP in oxtel, with the `opamp` feature** (off by default; `opamp-websocket` adds `ws://` and `wss://`). Set `OXTEL_OPAMP_ENDPOINT`, or call `Builder::with_opamp(endpoint)`, and a management server sees the program and its telemetry's health, and changes its sampling, its traces and logs filters and which signals are exported while it runs: [remote configuration](https://oxtel.agentstatelabs.com/guide/opamp/). `OXTEL_OPAMP_HEADERS` adds headers, and `https` and `wss` use OTLP's TLS files. A setting a configuration leaves out goes back to the program's own, and a configuration that doesn't parse changes nothing. Traces off samples nothing, logs off exports no log records, and metrics off pauses the periodic exporters while totals keep adding up. The startup line names the server. Without an endpoint, nothing changes, and without the feature, there's no OpAMP code. CI checks it against opamp-go's example server, OpenTelemetry's reference OpAMP server.

### Changed
- **An `error`-level event inside a span marks the span as failed,** as tracing-opentelemetry does by default. So a function with `#[instrument(err)]` that returns an error now ends with its span's status `Error`, described by the error. Before, only an `otel.status_code` field set a status. A span that records `otel.status_code` itself keeps the status it records. The description is the event's `error` field or, without one, its message.
- **Threads that collide on a contended counter's slot move apart.** A thread whose update to its slot collides with another thread's now moves to another slot, as Java's `LongAdder` does. Before, two busy threads that drew the same slot shared it for as long as they ran. Two such threads now add 6× faster, and 64 threads on one series 1.6× faster. Uncontended counters are unchanged. bench/RESULTS.md has the measurements.
- **Contended histograms spread over per-thread shards,** as contended counters spread over slots. When threads record into one histogram series at the same moment, the series grows shards, each with its own bucket counts, sum, minimum and maximum, and a collection merges them. Eight threads recording into one series went from 105 ns a record, slower than the official SDK and metrics-exporter-prometheus, to 0.87 ns, 44× faster than the official SDK. A series that isn't contended is unchanged and costs no extra memory.

### Fixed
- **The built-in Prometheus endpoint listens on every address its host resolves to.** On macOS `localhost` resolves to `[::1]` first, and the endpoint listened there alone, so a scraper pointed at `127.0.0.1:9464` was refused. Now both answer. An address that can't be bound is skipped, and it's an error only if none can be. With port 0, every address gets the same port.

## [0.4.2] - 2026-11-28

A helper for testing which names telemetry is recorded under, and a new home for the documentation: https://oxtel.agentstatelabs.com, now every crate's homepage, with the README that crates.io shows pointing to it. Coming from 0.4.1, nothing else changes.

### Added
- **`oxtel_sdk::testing`, for testing what's recorded under which names.** `recorded_names(&spans, &metrics)` turns what a pipeline recorded into sorted text of its names: each span's scope, kind and name with its attribute keys, and each metric's instrument, name and unit with its label keys. Values are left out, so the text changes only when a name does. `assert_recorded_names` keeps that text in a file and fails when it changes, or rewrites the file when asked. oxtel's own instrumentation crates now keep what their tests record this way, and the site's list of every span and metric is generated from those files.

### Changed
- **The documentation site is at https://oxtel.agentstatelabs.com.** Every crate's `homepage` now points there, and the old address, agentstatelabs.github.io/oxtel, redirects to it.
- **The README is a short pointer at the site:** the pitch, the three steps, what oxtel works with, the benchmarks' headline and the principles. The settings, what each crate records, and guides for backends, deployment and moving from other setups are on the site.

## [0.4.1] - 2026-11-27

MCP servers over streamable HTTP can be instrumented, with the new `oxtel_rmcp::InstrumentedHandler`, and oxtel-rmcp's spans are fixed in two ways: a request without the client's trace starts a trace of its own, and `mcp.protocol.version` is the version the session agreed on. Coming from 0.4.0, nothing else changes.

### Added
- **`oxtel_rmcp::InstrumentedHandler`, for MCP servers over streamable HTTP.** rmcp 3's `StreamableHttpService` takes only a `ServerHandler`, and `Instrumented` is a service, so oxtel-rmcp 0.4.0 couldn't instrument a server served over HTTP. `InstrumentedHandler` instruments a `ServerHandler` as `Instrumented` does a service, and is one itself: `StreamableHttpService::new(|| Ok(InstrumentedHandler::new(server)), ...)`.
  - Over HTTP, spans record `network.transport` `tcp`, `network.protocol.name` and `version`, and, for a session, `mcp.session.id`. Tests check this through rmcp's own HTTP server and client.
  - It sees a request once rmcp hands it to one of the handler's methods. So, unlike `Instrumented`, it doesn't record requests rmcp turns away itself, such as one for an unsupported protocol version. A `subscriptions/listen` request isn't recorded either.

### Fixed
- **An MCP server span without the caller's trace now starts a trace of its own.** Before, it became a child of whatever span the transport ran it in. rmcp runs a whole stdio session, or an HTTP request, inside a span of its own, at `info`. So every request that didn't carry a trace of the client's, such as `initialize`, `tools/list` and tool calls from clients that don't propagate, joined one long trace.
- **`mcp.protocol.version` is the version the session agreed on.** Before, a server recorded the version the client's `initialize` asked for, which can differ: rmcp's HTTP client asks for 2026-07-28, and a server with sessions agrees on 2025-11-25. Without an `initialize`, it's read from the request, as protocol 2026-07-28 sends it.

## [0.4.0] - 2026-11-26

Metrics for every backend, and three new crates. OTLP can now carry deltas instead of totals and base-2 exponential histograms, as some backends prefer, and views change a metric's name, buckets or attributes without touching the code that records it. OTLP can also go over gRPC, with the new `grpc` feature, use TLS certificate files, or be written as OTLP/JSON lines to standard output or a file. The new crates instrument reqwest clients (`oxtel-reqwest`), calls to generative AI models (`oxtel-genai`) and the tokio runtime (`oxtel-tokio`).

Coming from 0.3, metrics stay cumulative, with explicit buckets, unless an exporter asks otherwise. Three changes can break a build: oxtel-rmcp needs rmcp 3; a `match` on `oxtel_sdk::metrics::PointValue` needs an arm for `ExponentialHistogram`, and one on `oxtel_otlp::Protocol` an arm for `Grpc`; and code that builds a `MetricFamily` itself needs its new `temporality` field.

### Added
- **Delta temporality**, for backends that prefer it. `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE=delta` (or `lowmemory`, which is the same for oxtel's synchronous instruments) makes an OTLP exporter's counters and histograms report the change since its previous export, as the specification defines it.
  - Series with no new measurements are left out.
  - A histogram's min and max are the interval's.
  - Only exemplars from the interval are sent.
  - Each delta's start time is the previous export's time.
  - Gauges have no temporality. Prometheus and other readers keep their totals, and so does each other exporter: temporality is per exporter.
- **Exponential histograms.** `OTEL_EXPORTER_OTLP_METRICS_DEFAULT_HISTOGRAM_AGGREGATION=base2_exponential_bucket_histogram` makes an OTLP exporter's histograms base-2 exponential: up to 160 buckets per sign, at the finest scale (up to 20) that holds the recorded range, rescaled as it grows, with zeros counted apart.
  - They're kept alongside the explicit buckets only when an exporter asks for them, so Prometheus scrapes are unchanged.
  - They work with delta temporality: deltas are exact across a change of scale.
- **Both in a configuration file:** the `temporality_preference` and `default_histogram_aggregation` of an `otlp_http`, `otlp_grpc` or `otlp_file/development` exporter, which were warned about before. File exporters sharing a stream each keep their own.
- **Views**, from a configuration file's `meter_provider.views` or `MeterProviderBuilder::with_view`.
  - A view selects instruments by name (with `*` and `?`), type, unit or meter name. The first view that selects an instrument applies.
  - It can rename the metric or change its description.
  - It can drop the metric, give it explicit buckets (with or without min and max), or make it an exponential histogram for every reader.
  - It can keep only some attributes, or all but some, and set its own series limit.
  - Observable instrument types select nothing, since the `metrics` facade has none, and a `sum` or `last_value` aggregation leaves an instrument as it is. Both are warnings.
- `MetricExporter` has two new methods, `temporality` and `histogram_aggregation`, with cumulative and explicit defaults, which the periodic reader asks. `InMemoryMetricExporter`, `OtlpHttpExporterBuilder` and `OtlpFileExporter` can set both.
- **OTLP over gRPC**, with the new `grpc` feature of oxtel and oxtel-otlp. `OTEL_EXPORTER_OTLP_PROTOCOL=grpc`, for every signal or one, sends to the collector services' `Export` methods at the endpoint, used as is and `http://localhost:4317` by default, with gzip, headers as metadata, partial-success counts, and the specification's retries (`UNAVAILABLE` and the other retryable codes). In a configuration file, it's the `otlp_grpc` exporter.
  - It's tonic's HTTP/2 client, run on a small tokio runtime the exporter owns, so it works from any program, async or not, and from inside a runtime.
  - Failures read as OTLP/HTTP's do: `UNAUTHENTICATED` is reported as status 401, with the hint to check the credentials.
  - Without the feature, `grpc` falls back to `http/protobuf` with a warning, as before.
  - CI's Collector conformance tests now run every signal over gRPC too.
- **TLS certificate files, for every protocol.** `OTEL_EXPORTER_OTLP_CERTIFICATE` names the certificates that verify the receiver, in place of the bundled roots, and `OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE` and `_CLIENT_KEY` a client certificate and key for mutual TLS. Each also has a per-signal variable, such as `OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE`. A configuration file's `tls` (`ca_file`, `cert_file` and `key_file`) works too, where it was warned about before.
  - A file that can't be read, or a certificate without its key, is a warning at startup naming the file. That signal isn't sent, and if it's tried anyway, each export fails saying why.
  - In code: `OtlpHttpExporterBuilder::with_certificate`, `with_client_certificate` and `with_tls`.
- **OTLP/JSON lines to standard output or a file**, the specification's OTLP file exporter. Each export becomes one line of OTLP/JSON, the encoding OTLP/HTTP uses, so the Collector's `otlpjsonfile` receiver reads it back without loss; CI checks that it does, for every signal.
  - In a configuration file: `otlp_file/development`, with `output_stream: stdout` (the default) or `file:///path/to/traces.jsonl`. Exporters naming the same stream share it, so lines never interleave. A file that can't be opened is a warning, and that exporter is left out.
  - In code: `oxtel_otlp::OtlpFileExporter::stdout()` or `::file(path)`, for any pipeline. It needs no HTTP client, so it works without oxtel-otlp's `http-proto` feature.
  - The startup line names it: `traces: /var/log/traces.jsonl (OTLP/JSON lines)`.
- **`oxtel-reqwest`, a new crate: HTTP client spans and metrics for reqwest 0.13.** `oxtel_reqwest::client(reqwest::Client::new())` wraps a client in reqwest-middleware's `ClientWithMiddleware`, whose methods are reqwest's own, so call sites don't change. Every request gets a client span named for its method, W3C trace context in its headers, and `http.client.request.duration`, as oxtel-tower's client layer records them. A request that gets no response is an error, with `error.type` saying why: `timeout`, `connect`, `redirect`, `body`, `decode` or `request`. The query string and URL credentials are never recorded. With other middleware, add `oxtel_reqwest::HttpClientMiddleware` among them.
- **`oxtel_tower::ClientCall`**, for instrumenting an HTTP client that isn't a tower service: it records a request as `HttpClientLayer` does.
- **`oxtel-genai`, a new crate: spans and metrics for calls to generative AI models**, as the GenAI semantic conventions describe them, for any model client. Say what a call is when it starts, `oxtel_genai::chat("ollama", "llama3.2").server("localhost", 11434).start()`, make the call inside its span, and end it with what came back: `.response_model(..).input_tokens(..).output_tokens(..).finish()`, or `.fail("timeout")`.
  - A client span named `{operation} {model}`, with the provider, the model, the server, the request's settings (`max_tokens`, `temperature`, `top_p`, `top_k`, penalties, `seed`, choices, streaming), the response's id and model, and the tokens used.
  - `gen_ai.client.inference.duration`; token usage as `gen_ai.client.inference.usage.input_tokens` and `.output_tokens` counters by `gen_ai.token.modality`, and as `gen_ai.client.inference.operation.input_tokens` and `.output_tokens` histograms per call; for streamed responses, `Call::chunk` records `gen_ai.client.inference.time_to_first_chunk` and `.time_per_output_chunk`.
  - Embeddings calls record `gen_ai.client.operation.duration`, since they aren't inference.
  - Token metrics are recorded only when the call reports its tokens, as the conventions require. No prompt or completion content is recorded.
- **The GenAI conventions' histogram buckets.** `gen_ai.client.inference.duration` and the other GenAI durations get bounds from 0.01 s to 81.92 s, and the per-call token histograms powers of four from 1 to 67,108,864, as the conventions advise. They're exported from `oxtel_sdk::metrics` as `GENAI_SECONDS_BUCKETS` and `GENAI_TOKEN_BUCKETS`.
- **`oxtel-tokio`, a new crate: tokio runtime metrics.** `let _runtime = oxtel_tokio::record(&Handle::current());` records every ten seconds, until the value it returns is dropped:
  - `oxtel.tokio.worker.count`, the worker threads;
  - `oxtel.tokio.task.count`, the tasks spawned and not yet finished;
  - `oxtel.tokio.global_queue.length`, the tasks waiting in the global queue;
  - `oxtel.tokio.utilization`, the share of the workers' time spent running tasks since the last recording, from 0 to 1.
  - Built with `--cfg tokio_unstable`, it also records the blocking pool: `oxtel.tokio.blocking.thread.count` by state (`busy` or `idle`) and `oxtel.tokio.blocking.queue.length`.
  - The OpenTelemetry conventions define no tokio metrics, so these are named under `oxtel.`.
  - It records on a thread of its own, so it keeps going when the runtime is too busy to run anything else. `oxtel_tokio::Sampler` records on demand instead, and `with_name` labels each runtime of a program that has several.
  - It needs tokio 1.45 or later.

### Changed
- **`oxtel-rmcp` now requires rmcp 3.** It moves from rmcp 1.6+ to 3.5+, because it wraps rmcp's own server and client types and so must use the same major version as your program. Upgrade rmcp to 3 together with oxtel-rmcp; programs still on rmcp 1 should stay on oxtel-rmcp 0.3 until then. A client notification that rmcp adds after 3.5 is recorded with `mcp.method.name` set to `_OTHER` until oxtel knows its name.
- **`PointValue` has a new variant**, `ExponentialHistogram`, and `MetricFamily` a `temporality` field. Code matching on `PointValue` needs an arm for it.
- **`OtlpHttpExporterBuilder::with_endpoint` and `with_url` resolve the URL when the exporter is built**, so they work whichever protocol is chosen, before or after them. `Protocol` has a third variant, `Grpc`, so a `match` on it needs an arm for it.
- **The startup line names pull metrics plainly.** With `with_pull_metrics`, it now says metrics are `kept for the program to serve, e.g. at /metrics`, instead of `the program's own setup`, which it keeps for the program's own hooks.
- **The port 4317 warning says what to do:** set `OTEL_EXPORTER_OTLP_PROTOCOL=grpc`, or use port 4318. It's given only for OTLP over HTTP.
- **oxtel-tower's client spans record the response's HTTP version** in `network.protocol.version`, rather than the version the request asked for, which can differ once HTTP/2 is negotiated.

## [0.3.1] - 2026-10-13

Spans cost less when nothing exports them. Coming from 0.3.0, nothing else changes.

### Changed
- **Spans cost less when nothing exports them.** A `TracerProvider` with no exporter or processor used to record every sampled span's name, fields and events, then drop them when the span closed. Now such spans get their ids and sampling decision, which log records, propagation and anything reading `current_span_context` use, and record nothing else. In AgentStateGraph's overhead benchmark, that recording was about 5% of a local request's time, with telemetry on and nothing exported.

## [0.3.0] - 2026-10-12

Databases. A new crate, `oxtel-sql`, gives every query a span named for what it does (`SELECT users`) and a `db.client.operation.duration` measurement, under the semantic conventions' names, with the query's text recorded and its values left out: SQLite in one line, PostgreSQL through tokio-postgres or a deadpool pool, and sqlx 0.8 and 0.9 by wrapping the pool, with failures, their error codes and connection pool metrics where the client reports them. And with no code change at all, `oxtel::init()` now records sqlx's queries from the events sqlx already writes: oxtel's first mapping from a library's own logs to conventional telemetry. The [databases guide](https://agentstatelabs.github.io/oxtel/guide/databases/) says which to use.

Coming from 0.2, only the version number changes. The new sqlx mapping acts only on sqlx's own events; `OXTEL_MAPPINGS=none` turns it off.

### Added
- **`oxtel-sql`, a new crate: database client spans and metrics.** For SQLite, `oxtel_sql::rusqlite::instrument(&conn)` (the `rusqlite` feature) uses SQLite's own trace hooks, so call sites don't change. Any rusqlite from 0.33 to 0.40 works.
  - Every statement gets a client span named by its query summary, as the database conventions define it (`SELECT users`, `INSERT shipping_details SELECT orders`), with `db.system.name`, `db.query.summary` and `db.query.text`. Statements run inside another span are its children.
  - `db.client.operation.duration`, by system and query summary, measured by SQLite itself.
  - `db.query.text` is the statement with every literal (strings, numbers, blobs, booleans, dollar-quoted strings) replaced by `?`, comments removed, and `IN` lists of literals collapsed, so values never reach telemetry. Placeholders stay. `oxtel_sql::record_query_text(false)` leaves it off.
  - `oxtel_sql::summarize` and `oxtel_sql::sanitize` are public, for instrumenting other clients.
- **`oxtel-sql`: PostgreSQL**, through tokio-postgres (the `postgres` feature). tokio-postgres doesn't expose a prepared statement's SQL, so the client is wrapped where the connection is made: `oxtel_sql::postgres::Client::new(client, &config)`.
  - `query`, `query_one`, `query_opt`, `execute`, `batch_execute` and `simple_query`, on clients and transactions, are each recorded as a call: a client span named by its query summary, with `db.namespace`, `server.address` and `server.port` from the connection's configuration, and `db.client.operation.duration`. Starting, committing and rolling back a transaction, and savepoints, are calls too.
  - A failed call records the error's SQLSTATE as `db.response.status_code` and `error.type`, on the span and the metric, and marks the span as an error.
  - `prepare` returns a statement that keeps its text, so the calls running it are named. Preparing isn't recorded as a call of its own.
  - The wrappers dereference to tokio-postgres's types, so methods they don't wrap still work, without telemetry. `GenericClient` takes either a client or a transaction, as tokio-postgres's own sealed trait does.
  - With the `deadpool-postgres` feature, `oxtel_sql::postgres::Pool` wraps a deadpool-postgres pool so every client taken from it is instrumented, including `prepare_cached`.
  - The pool also records the conventions' connection pool metrics, by `db.client.connection.pool.name` (`address:port/database` unless named with `with_name`): `db.client.connection.count` by state (`idle`, `used`), `db.client.connection.max`, `db.client.connection.pending_requests`, `db.client.connection.wait_time`, `db.client.connection.use_time` and `db.client.connection.timeouts`. They're still in development in the conventions, so their names may change.
- **`oxtel-sql`: sqlx 0.8 and 0.9, by wrapping the pool** (the `sqlx-0.8` and `sqlx-0.9` features): `oxtel_sql::sqlx::v0_9::Pool::new(pool)`, and `v0_8` likewise. Queries run on `&pool`, on `&mut tx` from its `begin`, or on `&mut conn` from its `acquire` each get a client span named by the query summary, with `db.system.name`, `db.namespace` and the server from the pool's connection options, `db.query.text` and `db.response.returned_rows`, and `db.client.operation.duration`, from when the query starts on its connection.
  - A failed query records the database's error code (a SQLSTATE for PostgreSQL and MySQL) as `db.response.status_code` and `error.type`, or sqlx's error kind, such as `sqlx::Error::PoolTimedOut`, and marks its span as an error. `BEGIN`, `COMMIT` and `ROLLBACK` are calls too.
  - The pool records the connection pool metrics, as the deadpool wrapper does. A connection sqlx is still returning to the pool counts as idle.
  - This is what sqlx's own events can't say. Queries through the wrapper aren't recorded again by oxtel's sqlx mapping: oxtel-sql's spans now have the target `oxtel_sql` exactly, which the mapping looks for, as it now also looks for `oxtel_sql::…`.
  - With sqlx 0.9 it needs sqlx's `macros` feature (on by default), because sqlx 0.9's executors have `describe` only then, and the wrapper implements it.
- **Database spans from sqlx, with no code change.** sqlx writes an event as each query finishes; `oxtel::init()` now turns it into a database client span, a child of the span the query ran in and as long as sqlx measured, and `db.client.operation.duration`. The span is named by the query summary and carries `db.query.text` (literals replaced by `?`) and `db.response.returned_rows`. This is oxtel's first mapping: telemetry under the conventions' names from what a library already logs (the `mappings` feature, on by default; `OXTEL_MAPPINGS=none` or `Builder::without_mappings` leaves it out).
  - What sqlx's event doesn't carry, the span can't have: a failed query isn't marked as an error, and `db.system.name` is `other_sql` unless the database is named with `Builder::with_mapping(oxtel::mappings::Sqlx::new().with_system(…))`. The event is only written while sqlx's statement logging is on, as it is by default. The [databases guide](https://agentstatelabs.github.io/oxtel/guide/databases/) compares this with wrapping sqlx's pool.
  - sqlx's events reach the trace layer alone, not local or exported logs, and the bridge from the `log` crate keeps the level your filters set.
  - Tested against sqlx 0.8 and 0.9 on PostgreSQL. An event of another shape is left alone rather than recorded wrong, and a query oxtel-sql's wrapper records isn't counted again.
- `oxtel-sdk`: `EventMapping` and `TracerProviderBuilder::with_event_mapping`, to record a library's events as spans after the fact, back-dated by how long the operation took and sampled like any other span.
- `oxtel_sql::records_query_text`, for instrumentation outside oxtel-sql that follows its setting.
- `db.client.operation.duration` gets the bucket bounds the conventions advise for it (1 ms to 10 s) by default. `DB_SECONDS_BUCKETS` names them.

## [0.2.0] - 2026-10-10

Made to be used without knowing OpenTelemetry. `oxtel::init()` with nothing configured now gives structured logs: text on a terminal, JSON anywhere else. One variable, `OTEL_EXPORTER_OTLP_ENDPOINT`, then sends traces, metrics and logs to a collector, with no code changes. oxtel says what it set up when it starts, and says so when sending fails and what to check. The README opens with three plain steps, and a new [guide](docs/guide.md) has the terms worth knowing, recipes and troubleshooting.

Two defaults change, so read the first two entries below if you use 0.1.

### Changed
- **Nothing is exported until it's configured.** `oxtel::init()` used to send traces, metrics and logs to `localhost:4318` when no variable was set, as the specification's defaults say. Now a signal exports over OTLP once `OTEL_EXPORTER_OTLP_ENDPOINT` or its own endpoint is set, or when `OTEL_{TRACES,METRICS,LOGS}_EXPORTER` names `otlp`, which still means `localhost:4318` by default. A program that relied on the old default sets `OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318`. Configuration files are unchanged. This is oxtel's one deliberate departure from the specification's defaults.
- **Logs are written locally by default**, to standard error: readable text when that's a terminal, flat JSON otherwise, so containers and log shippers get JSON with nothing to set. `OXTEL_LOG_FORMAT=none` or `Builder::without_local_logs` turns them off. A writer given to `with_local_logs_writer` gets flat JSON unless a format is chosen.
- **`oxtel-tower` logs every request by default**: a `request` line at `info` with the status and duration, or at `error` for a 5xx. `.with_access_log(false)` turns it off.
- **Local log lines leave out `otel.*` fields**, such as `otel.name` and `otel.kind`, which instruct the trace layer rather than describe the work. In text, a span is shown by its `otel.name` (`GET /orders/{id}` rather than `HTTP server request{…}`), and the fields of instrumentation spans, those that set `otel.kind`, are left to the JSON formats.
- With no log pipeline and no span exporter, events are no longer kept as span events that nothing would export.

### Added
- **A startup line that says what was set up**, in plain words: where log lines go and in what format, and where traces, metrics and logs are sent, or that they aren't and which variable changes that. `install` logs it at `info` with the target `oxtel`, and `Guard::summary` and `Telemetry::summary` return it:
  ```text
  log lines: standard error, as JSON; traces, metrics and logs: not exported (set OTEL_EXPORTER_OTLP_ENDPOINT to send them to a collector)
  ```
- **Failed exports are reported**, in plain words, where they used to be only counted: a warning with the target `oxtel` names the destination, what went wrong and what to check (`couldn't send 1 span to http://127.0.0.1:1/v1/traces (OTLP): io: Connection refused. Is the receiver running, and reachable from here?`). After the first, failures are counted quietly and reported at most once a minute, and one line says when sending works again. A full queue that drops items is reported the same way. The warnings are raised with oxtel's own telemetry suppressed, so local logs show them but they're never exported.
- A startup warning when an OTLP endpoint uses port 4317, the usual port for OTLP over gRPC, which oxtel doesn't speak yet.
- **A logs-only build.** `oxtel` with `default-features = false` writes local text, JSON or ECS logs and pulls in no HTTP or TLS crates; CI checks the dependency tree.
- Examples: [`examples/logs.rs`](examples/logs.rs), structured logs with no collector and no configuration; [`examples/web.rs`](examples/web.rs), an axum service with request logs, spans and metrics that shuts down gracefully on Ctrl-C, so nothing pending is lost.
- `OXTEL_LOG_FORMAT=auto`, the new default.
- `OXTEL_LOG_OUTPUT=stderr|stdout` and `Builder::with_local_logs_output(LogOutput::Stdout)`, to move local logs to standard output. Standard error stays the default, since standard output is the protocol channel for MCP servers over stdio.
- `destination()` on `SpanExporter`, `LogExporter` and `MetricExporter`: where an exporter sends data, in a few words for people, without credentials. It has a default, so existing exporters keep compiling. `OtlpHttpExporter::destination(signal)` gives a signal's URL with credentials, query and fragment removed.
- `OtlpHttpExporter::protocol` and `Protocol::name`.
- A bad `OXTEL_LOG_FORMAT` or `OXTEL_LOG_OUTPUT` is now reported when a configuration file is in use, too.

## [0.1.0] - 2026-10-10

The first release. oxtel turns what Rust code already records with `tracing` and `metrics` into standard OpenTelemetry output: traces, metrics and logs over OTLP/HTTP, Prometheus and OpenMetrics scrapes, and local text or JSON logs. One call, `oxtel::init()`, sets it up from the standard `OTEL_*` variables or a declarative configuration file. Ready-made instrumentation covers HTTP (tower, axum, hyper) and MCP (rmcp).

What the release claims is checked in CI:
- output against a real OpenTelemetry Collector, in protobuf and JSON;
- Prometheus output against Prometheus's own tools;
- configuration files against the published schema;
- names against the semantic conventions, generated with OpenTelemetry Weaver;
- every parser of outside input, with property tests and fuzzing.

Benchmarks against the official OpenTelemetry Rust stack are in `bench/RESULTS.md`. The API will change before 1.0. The MSRV is Rust 1.94.

| Crate | What it is |
|---|---|
| `oxtel` | One-call setup from the environment or a configuration file |
| `oxtel-sdk` | The data model, `tracing` layers, `metrics` recorder, processors, samplers, resources |
| `oxtel-otlp` | OTLP/HTTP export, protobuf or JSON |
| `oxtel-prometheus` | Prometheus and OpenMetrics exposition, and a `/metrics` endpoint |
| `oxtel-config` | Declarative configuration (`OTEL_CONFIG_FILE`) |
| `oxtel-semconv` | The semantic conventions as constants |
| `oxtel-tower` | HTTP server and client instrumentation |
| `oxtel-rmcp` | MCP server and client instrumentation |

### Added
- **`oxtel-semconv`: the semantic conventions as Rust constants**, generated with OpenTelemetry Weaver 0.26.1 from semantic-conventions v1.44.0 and, for `genai`, the GenAI and MCP conventions at a pinned commit of semantic-conventions-genai.
  - `attribute::HTTP_REQUEST_METHOD` and the rest are documented from the conventions themselves, including their well-known values and stability.
  - `metric::HTTP_SERVER_REQUEST_DURATION` and the rest are `Metric` values: name, instrument, unit, description.
  - `attribute::is_defined` and `metric::by_name` check names at run time.
  - Stable conventions are always present; those in development need the `experimental` feature. Deprecated ones are left out. The templates are oxtel's own.
  - `cargo run -p xtask -- gen-semconv` regenerates the crate. A new CI job, `semconv`, does so with the checksum-verified Weaver release and fails if the committed code differs.
  - New tests in `oxtel-tower` and `oxtel-rmcp` run real requests and check every attribute and metric label they record against the conventions, and every metric's instrument and unit.
- **Declarative configuration** (`oxtel-config`, and the facade's `config` feature, on by default). When `OTEL_CONFIG_FILE` names a file, oxtel builds every pipeline from it, and other `OTEL_*` variables count only where the file substitutes them.
  - Schema 1.x: `disabled`; `resource` (typed attributes, `attributes_list`, `schema_url`, `detection/development` detectors); `attribute_limits`; `propagator`; and per signal, limits, samplers (`always_on`, `always_off`, `trace_id_ratio_based`, `parent_based`), `batch` and `simple` processors, OTLP/HTTP and console exporters, periodic readers, the `prometheus/development` pull exporter, `exemplar_filter` and cardinality limits.
  - Environment substitution follows the spec: `${NAME}`, `${env:NAME}`, `${NAME:-default}` and `$$`, in values only. Unquoted values are typed by the YAML 1.2 core schema after substitution; quoted ones stay strings. A substituted value is never read as YAML structure.
  - Unknown keys and unsupported parts (views, gRPC, TLS files, delta temporality, non-default parent-based children) are reported as warnings, logged with the target `oxtel`. Wrong types, a missing or 2.x `file_format`, and malformed YAML are errors that name the field or line. `init()` returns `Error::Config` rather than starting misconfigured.
  - The configuration project's v1.2.0 examples are vendored and parsed in tests. CI checks `examples/otel-config.yaml` and those examples against the published schema. A fuzz target covers the parser.
- **OTLP/JSON** (`http/json`) for every signal, chosen by `OTEL_EXPORTER_OTLP_[SIGNAL_]PROTOCOL` or `with_protocol`. It follows the OTLP specification's JSON rules:
  - lowerCamelCase field names;
  - trace and span ids in hex, not base64;
  - enums as integers, and 64-bit integers as strings;
  - `NaN` and infinities as the protobuf mapping's strings;
  - default values left out.

  The encoder is oxtel's own, built from the same request structs as protobuf, so there's no new dependency. Partial-success counts are read from JSON replies too. Collector conformance runs every signal in both encodings.
- **Resource detection** (`oxtel_sdk::resource`). The default resource now describes where the process runs. What's detected ranks below `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_SERVICE_NAME` and the builder.
  - `service.instance.id`: a random UUID per process start.
  - `host.name`, `host.arch` and, on Linux, `host.id` (the machine id).
  - `os.type` and, on Linux, `os.name`, `os.version` and `os.description` from os-release.
  - `process.pid`, `process.parent_pid`, `process.executable.name` and `.path`. The command line isn't recorded; it may carry secrets.
  - `container.id` from `/proc/self/cgroup`, as Docker, containerd, CRI-O and Podman name it under cgroup v1 or v2, or from `/proc/self/mountinfo` when a cgroup namespace hides it.
  - Inside Kubernetes: `k8s.namespace.name` from the service account, `k8s.pod.name`, `k8s.pod.uid` from the cgroup path, and `k8s.node.name` from `K8S_NODE_NAME`.
  - Detectors read files and the environment only, never spawning processes or calling the C library. `OTEL_EXPERIMENTAL_RESOURCE_DETECTORS` (`service`, `host`, `os`, `process`, `container`, `k8s`, or `none`) chooses which run.
  - `ResourceBuilder::with_detector` and the facade's `with_resource_detector` add a detector of your own, such as a cloud provider's.
  - `without_env()` now also skips detection, so a resource built that way is exactly what the code says.
- **`oxtel-rmcp`: MCP instrumentation for rmcp**, following the OpenTelemetry MCP conventions (development status).
  - `Instrumented::new(server)` wraps any rmcp server. Each request and notification gets a span named `{mcp.method.name} {target}` (`tools/call commit`), continuing the caller's trace from W3C keys in `params._meta`.
  - Span attributes: `mcp.method.name`, `jsonrpc.request.id`, `mcp.protocol.version`, `gen_ai.tool.name` with `gen_ai.operation.name` `execute_tool`, `gen_ai.prompt.name`, `mcp.resource.uri` and `network.transport`. Over HTTP, also `mcp.session.id` and `network.protocol.*`.
  - A tool result with `isError` sets `error.type` `tool_error`. JSON-RPC error codes go in `rpc.response.status_code`. The caller's mistakes (parse errors, unknown methods or tools, invalid params, unknown resources) aren't marked as server failures; other codes set `error.type` and status Error with the message.
  - `mcp.server.operation.duration` per request, and `mcp.server.session.duration` when a session ends.
  - With the `client` feature, `client::send` and `client::call_tool` send requests in client spans, writing `traceparent` into `params._meta`, and record `mcp.client.operation.duration`.
  - Tool arguments and results (`gen_ai.tool.call.arguments`, `.result`) are recorded only with `with_payloads(true)`, cut at 16 KiB.
- **`oxtel-tower`: HTTP instrumentation** for tower services, and so axum and hyper, following the semantic conventions.
  - `HttpServerLayer`:
    - a span per request named `{method} {route}`, continuing the caller's W3C trace (switchable off at trust boundaries);
    - `http.request.method` (`_OTHER` for unknown methods, with the original), `url.path`, `url.scheme`, `http.route`, `server.address`/`port`, `network.protocol.version`, `user_agent.original` and `http.response.status_code`;
    - `error.type` and status Error for 5xx;
    - `http.server.request.duration` and `http.server.active_requests`, labelled by route rather than path so series stay bounded. Cancelled requests are uncounted too.
    - With the `axum` feature, the route comes from `MatchedPath`. `with_route` serves other routers. `with_access_log` adds an event per request, at `error` for 5xx. `with_span` with `server_span!` lets a program declare fields of its own for later middleware to record.
  - `HttpClientLayer`: client spans, `traceparent` sent with each request, `error.type` for 4xx, 5xx and failures, and `http.client.request.duration`. `url.full` leaves out credentials and the query.
  - `MetricsService`: Prometheus `/metrics` as a tower service, with per-scrape format negotiation.
- **Local log output** (`oxtel_sdk::logs::LocalLayer`): each event as a line, on standard error or a writer of your choice, carrying its span's trace and span ids.
  - `text`: like `tracing`'s own output: time, level, the span chain with its fields, target, message and fields.
  - `json`: one flat object per line: `timestamp`, `level`, `target`, `message`, `trace_id`, `span_id`, then every enclosing span's fields (inner wins) and the event's, under their names as written. A field named like a fixed key is written as `fields.<name>`, so lines never repeat a key.
  - `ecs`: the ecs-logging layout (`@timestamp`, `log.level`, `message`, `ecs.version` first), with `log.logger`, `log.origin.*`, `trace.id`, `span.id` and the resource's `service.name`, `service.version` and `service.environment`.
  - JSON is written by oxtel itself, with no serde dependency; it stays valid for any value, with control characters escaped and non-finite numbers written as strings.
  - The facade adds it with `with_local_logs` (and `_filter`, `_writer`), or `OXTEL_LOG_FORMAT`. It keeps working when `OTEL_SDK_DISABLED` turns everything else off.
- **`oxtel`: one call sets everything up.** `oxtel::init()` builds traces, metrics and logs from the standard environment and installs them as the global `tracing` subscriber and `metrics` recorder. With the `log` feature (on by default), it also forwards the `log` crate's records.
  - `OTEL_SDK_DISABLED`, `OTEL_{TRACES,METRICS,LOGS}_EXPORTER` (`otlp`, `console`, `prometheus` for metrics, `none`), `OTEL_PROPAGATORS` and `OTEL_EXPORTER_PROMETHEUS_HOST`/`_PORT` are honoured. Unsupported values, such as `zipkin`, `b3` or the `grpc` protocol, are logged as warnings with the target `oxtel`, not errors.
  - Spans and log records are filtered by `RUST_LOG`-style directives (`info` by default), separately for each. The log layer sees the spans the trace layer records, so every record carries its span's ids.
  - With a log pipeline, events become log records; without one, span events.
  - `oxtel::builder()` adds a default service name, resource attributes, a sampler, filters, layers of your own, and hooks into each pipeline for extra exporters and processors, for distributions. `build()` returns the pipelines without installing them.
  - The guard shuts every pipeline down at once and waits at most 5 s (configurable), so an unreachable collector no longer delays exit by each pipeline's timeout in turn. Without a collector, the quick start used to take 14 s to exit; now it takes 5.
  - `oxtel::propagation` injects the current span's context and extracts a caller's, as `OTEL_PROPAGATORS` allows.
- **`oxtel-sdk`: the `console` exporter**, one readable line per span, log record or metric series, for development.
- **`oxtel-prometheus`: `PrometheusServer`**, a `/metrics` endpoint on its own thread using only the standard library, for programs without an HTTP server. It negotiates the format per scrape, answers `HEAD`, limits request heads to 8 KiB, and times out silent clients.
- **`oxtel-sdk`: periodic metric export.** `MeterProviderBuilder::with_periodic_exporter` exports through a `MetricExporter` from a background thread every `OTEL_METRIC_EXPORT_INTERVAL` (60 s), and once more when the last clone of the provider is dropped or `shutdown` is called. Each export carries cumulative values; nothing is sent when nothing has been recorded. `force_flush`, `shutdown` and `stats` (data points exported and failed) work as for the other signals. A provider can have several exporters, and Prometheus scrapes still read the same store.
- **`oxtel-otlp`: metrics over OTLP/HTTP.** Counters become monotonic cumulative sums (totals beyond `i64` become doubles), gauges become gauges, and histograms keep their buckets, min, max and one exemplar per bucket. The overflow series' `otel.metric.overflow` attribute is a boolean, as the specification defines. Checked against a real Collector in CI.
- **`oxtel-sdk`: oxtel's own metrics** (`oxtel_sdk::sdk_metrics`), off by default. When turned on, batch processors, the periodic reader and the OTLP exporter record `otel.sdk.*` metrics named by the semantic conventions: items processed and dropped (`error.type` = `queue_full` or `shutdown`), items exported, failed (`error.type` = the HTTP status, `timeout` or `transport`) or rejected, and the duration of each export and collection. Exporters report their server's address and port, without any credentials in the URL. Other exporters can record the same metrics with `ExporterMetrics`.
- **`oxtel-sdk`: logs from `tracing` events.**
  - `LogLayer`, from `LoggerProvider::layer`. Each event becomes an OpenTelemetry log record: the level becomes the severity, `message` the body, other fields attributes, and the target the instrumentation scope. A name given with `name:` becomes the event name.
  - Inside a span, a record carries the span's trace and span ids, even when the span isn't sampled.
  - Events forwarded from the `log` crate by `tracing-log` keep their original target.
  - Attribute limits from `OTEL_LOGRECORD_ATTRIBUTE_COUNT_LIMIT`; source file and line as `code.*` attributes on request.
  - Batch, simple and no-op processors. The batch processor shares the span processor's worker, configured from `OTEL_BLRP_*`.
  - **Events inside spans:** a tracer provider's `with_span_events(false)` sends events out as log records only, as OpenTelemetry now recommends.
- **`oxtel-otlp`: logs over OTLP/HTTP**, checked against a real Collector in CI.
- **Log records keep up to four attributes inline**, so a log event makes no heap allocation beyond copying its message and string values. That's the same as the official stack: a bare event costs the same, and an event inside a span is 1.6× faster (`bench/RESULTS.md`).
- **`oxtel-sdk`: traces from `tracing` spans.**
  - `TraceLayer`, a `tracing-subscriber` layer. Span fields become attributes. `otel.name`, `otel.kind`, `otel.status_code` and `otel.status_description` set the name, kind and status. Events inside a span become span events, and `follows_from` becomes a link.
  - A sampler decides when a span starts. Unsampled spans keep their ids, so logs and outgoing requests can still carry them.
  - Samplers: always on, always off, consistent trace-id ratio (using the trace id's 56 random bits) and parent-based, configured from `OTEL_TRACES_SAMPLER` and `OTEL_TRACES_SAMPLER_ARG`.
  - Processors:
    - a batch processor with a bounded queue, which drops and counts spans when full instead of blocking;
    - a simple processor;
    - a no-op processor.
  - Span limits from `OTEL_SPAN_*_COUNT_LIMIT`.
  - The resource reads `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES`. A program can set a default service name that operators can still override.
  - `oxtel_sdk::suppress` keeps export work from tracing itself.
- **`oxtel-sdk`: W3C Trace Context and Baggage.**
  - Parsing and injection of `traceparent`, `tracestate` and `baggage`, strict where the specs require.
  - Carriers for `HashMap` and, with the `http` feature, `http::HeaderMap`.
  - `attach_remote_parent` makes an extracted context the parent of the next span.
- **`oxtel-sdk`: metrics from the `metrics` facade.**
  - `MeterProvider`'s recorder stores counters, gauges and explicit-bucket histograms. Registration uses the facade's precomputed key hashes across 16 shards; recording through a handle is an atomic operation.
  - Labels given in any order land in the same series.
  - Each metric keeps at most `cardinality_limit` series (default 2000), counting the `otel.metric.overflow` series that takes the rest.
  - Histograms in seconds get the semantic conventions' duration buckets, others the specification's defaults. Buckets can be set per metric.
  - **Counters adapt to contention.** A counter stays one atomic until a compare-and-swap fails, which shows another thread is updating it at that moment. It then spreads across per-thread slots, each on its own cache line, and reading sums them. Eight threads on one series cost 0.4 ns per increment, against 20–58 ns for the official SDK. An uncontended counter keeps a single atomic.
  - A counter's value has its own cache line, and recording skips the exemplar check entirely when exemplars are off. Benchmarking showed cached-handle increments 22% faster and contended ones 24% faster as a result.
  - **Exemplars:** one per histogram bucket, and the latest per counter, linking a measurement to the trace it was made in. `OTEL_METRICS_EXEMPLAR_FILTER` chooses `trace_based` (the default: sampled spans only), `always_on` or `always_off`. Exemplars are skipped, not waited for, under contention.
  - `current_span_context()` is now cheap enough for hot paths, and finds the nearest recorded span when the current one is filtered out of traces.
- **Fuzzing and property tests for every parser of outside input:** `traceparent`, `tracestate`, `baggage`, extraction from carriers, `OTEL_RESOURCE_ATTRIBUTES` and `OTEL_EXPORTER_OTLP_HEADERS`.
  - Property tests (proptest, in `cargo test`) check that no input panics; that valid headers parse and round-trip; that versions above `00` read as `00` and `ff` is rejected; that uppercase and all-zero ids are rejected; that the 32-member and 180-entry limits hold; and that baggage values survive percent-encoding.
  - Coverage-guided fuzz targets (`fuzz/`, cargo-fuzz) check the same invariants, 60 s per target in CI.
  - They found one bug before this release: a `traceparent` with multi-byte characters made the parser panic, because it sliced the header at byte offsets. It now rejects non-ASCII input first, as the spec requires.
- **Conformance against a real OpenTelemetry Collector** (`conformance/`, run in CI). Spans exported over OTLP/HTTP, plain and gzipped, are checked as the Collector decodes them: ids, parents, remote-parent flags, kinds, typed attributes, status, events and links. `/metrics` is checked as the Collector's Prometheus receiver scrapes it: names, types, labels, values, and exemplars carrying the trace id.
- **Benchmarks** (`bench/`, not published) against `tracing-opentelemetry` with `opentelemetry_sdk` 0.33, and against `metrics-exporter-prometheus`. The setups are matched, and end-to-end runs use isolated processes. Results and method are in `bench/RESULTS.md`.
  - Traces: 1.5–7× less overhead per operation.
  - Metrics: 1.8–2.8× faster with attributes on each call, and at parity or faster with cached handles.
  - End to end: 1.9× the export throughput at 2.5× less CPU per span, with memory bounded.
- **`oxtel-prometheus`: Prometheus and OpenMetrics exposition.**
  - OpenMetrics 1.0, with exemplars, `# UNIT` and `# EOF`; or the classic text format. Chosen from the scrape's `Accept` header.
  - Names follow OpenTelemetry's Prometheus compatibility rules:
    - unit suffixes from UCUM (`_seconds`, `_bytes`, `_bytes_per_second`);
    - `_total` on counters, `_ratio` on dimensionless gauges;
    - sanitised names; label keys that collide have their values joined with `;`.
  - The resource becomes `target_info`, and series carry `otel_scope_name`; both can be turned off.
  - CI checks the output with `promtool check metrics` and with prometheus-client's strict OpenMetrics parser.
- **`oxtel-otlp`: one exporter for every signal.** `OtlpHttpExporter` is cheap to clone, and clones share one connection pool. Each signal takes its own endpoint, headers, compression, timeout and encoding from `OTEL_EXPORTER_OTLP_*` and `OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_*`. Each request's timeout is the time left in the export, so retries never overrun it.
- **`oxtel-otlp`: OTLP over HTTP with protobuf.**
  - Types generated from the official OTLP definitions, v1.11.1, with no `protoc` needed.
  - Endpoint, headers, compression and timeout from the `OTEL_EXPORTER_OTLP_*` variables.
  - gzip.
  - Retries with backoff for 429, 502, 503, 504 and connection failures, honouring `Retry-After`. Other failures aren't retried.
  - Rejected spans from partial-success responses are counted.

[Unreleased]: https://github.com/agentstatelabs/oxtel/compare/v0.4.3...HEAD
[0.4.3]: https://github.com/agentstatelabs/oxtel/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/agentstatelabs/oxtel/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/agentstatelabs/oxtel/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/agentstatelabs/oxtel/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/agentstatelabs/oxtel/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/agentstatelabs/oxtel/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/agentstatelabs/oxtel/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/agentstatelabs/oxtel/releases/tag/v0.1.0
