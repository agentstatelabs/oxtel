# oxtel-opamp: design

_Agreed 2026-12-05. [DESIGN.md](../DESIGN.md) decided on a client of our own (open question 5). This note settled how it works before any code was written; where the code differs, the note now says so. The guide's [remote configuration](https://oxtel.agentstatelabs.com/guide/opamp/) page is for users._

[OpAMP](https://github.com/open-telemetry/opamp-spec) lets a server see which programs are running and change some of their settings while they run. oxtel's client reports what the program is and whether its telemetry is getting through. It accepts three settings from the server and applies them without a restart: sampling, log levels and which signals are exported.

## Off unless asked

- **The crate.** `oxtel-opamp` is a separate, optional crate. `oxtel` gets an `opamp` cargo feature, off by default, so a program without it has no OpAMP code.
- **Turning it on.** Even with the feature on, the client starts only when an endpoint is set: `OXTEL_OPAMP_ENDPOINT` (OpenTelemetry defines no variable for an SDK's OpAMP client), or `oxtel::builder().with_opamp(endpoint)`.
- **Headers and TLS.** `OXTEL_OPAMP_HEADERS` takes the same `key=value,...` form as `OTEL_EXPORTER_OTLP_HEADERS`. `https` and `wss` use the same rustls setup and certificate-file settings as OTLP.
- **Visible when on.** The startup line names the OpAMP server whenever the client runs.

## Transport

- **Plain HTTP by default.** The client POSTs `AgentToServer` as `application/x-protobuf`, with a gzipped body over a size threshold, and reads `ServerToAgent` from the response. It polls every 30 s, or at the server's heartbeat interval. It sends an `OpAMP-Instance-UID` header.
  - This needs nothing beyond what `oxtel-otlp`'s `http-proto` feature already uses: ureq, rustls, prost and flate2.
- **WebSocket too, behind a `websocket` feature,** for `ws://` and `wss://` endpoints. Each frame is a varint header of 0 (the byte `0x00`) followed by the protobuf. The server can then push a new config at once instead of waiting for the next poll. This adds one new dependency, `tungstenite` (synchronous, no async runtime). *Agreed 2026-12-05,* along with the variable names above.
- **One background thread,** `oxtel-opamp`. There's no async runtime, as with the exporters.
  - Throttling follows the spec: on 429 or 503, or an `Unavailable` error response, the client honours `Retry-After` (or the response's `RetryInfo`), waiting at least the 30 s the spec recommends. Other failures are retried with exponential backoff from 1 s up to 2 minutes, with jitter.
  - Heartbeats come every 30 s, or at the interval the server offers in `OpAMPConnectionSettings.heartbeat_interval_seconds`; that is the only connection setting the client takes.
  - On shutdown, the guard sends a final `agent_disconnect`.
- **Wire types** are generated with prost from a pinned `opamp-spec` release by `xtask`, and checked in, as the OTLP types are.

## What the client reports

| Field | Value |
|---|---|
| `instance_uid` | The resource's `service.instance.id` as 16 bytes when it's a UUID (oxtel's own always is), so OpAMP and the telemetry name the instance the same way. Otherwise a new UUIDv7. If the server assigns a new uid, the client uses it for OpAMP. |
| `agent_description.identifying_attributes` | `service.name`, `service.namespace`, `service.version`, `service.instance.id` |
| `agent_description.non_identifying_attributes` | The rest of the resource: `host.*`, `os.*`, `process.*`, `telemetry.sdk.*`, `deployment.environment.name` |
| `capabilities` | `ReportsStatus`, `AcceptsRemoteConfig`, `ReportsRemoteConfig`, `ReportsEffectiveConfig`, `ReportsHealth`, `ReportsHeartbeat`. It doesn't take packages, connection settings or restart commands. |
| `health` | Healthy unless a pipeline's exports failed since the last report and none got through. `last_error` says how many items failed. `component_health_map` has `traces`, `metrics` and `logs`, each with its exported, failed and dropped counts as attributes, from the SDK's processor statistics. (The statistics keep counts, not the last error's text, and adding that would change a public struct.) |
| `effective_config` | The settings in force, in the remote-config format below |
| `remote_config_status` | The last remote config's hash, and `APPLIED` or `FAILED` with the reason |

Sequence numbers increase by one per message. When the server sets `ReportFullState`, the next message carries everything. Otherwise unchanged parts are left out. The client doesn't send a status report when a server message changed nothing (the spec warns of a loop otherwise).

## Remote configuration

The client reads the config map entry `""` (what opamp-go's example server sends), or else `oxtel`. Its body is YAML or JSON:

```yaml
sampler: parentbased_traceidratio   # an OTEL_TRACES_SAMPLER value
sampler_arg: 0.25                   # its OTEL_TRACES_SAMPLER_ARG
traces_filter: info,my_app=debug    # RUST_LOG-style directives
logs_filter: warn
signals: { traces: true, metrics: true, logs: false }
```

- **A full desired state.** A key that's left out goes back to what the program started with. An empty body undoes every remote change.
- **All or nothing.** An unknown key, a bad value (such as a `sampler_arg` outside 0 to 1, or one for a sampler that takes none) or a filter that doesn't parse fails the whole config. The client reports `FAILED` with the reason and keeps the previous settings. A config map with neither a `""` nor an `oxtel` entry fails too; an empty map is an empty document.
- **Nothing else can be changed remotely.** Endpoints, headers, credentials and exporters stay as the program set them, so a server can't redirect telemetry or read secrets.

How each setting is applied live, without `unsafe` or new dependencies in the SDK:

- **Sampler:** a `SamplerHandle` from the `TracerProvider`. Spans started after a change use the new sampler. Spans already started keep their decision. Today each span start reads the sampler directly. The handle adds a check of a version number to the start of every span, and the cached `Arc<Sampler>` is reloaded only when that number changes. It ships only if the span benchmarks in `bench/RESULTS.md` stay within noise.
- **Filters:** a reloadable filter around each layer's directives, for traces, logs and local output. A reload rebuilds `tracing`'s interest cache, so callsites the filters always or never enable cost nothing.
  - *As built:* oxtel's own filter rather than `tracing_subscriber::reload`, which takes a read lock (a shared atomic write) on every span's entry and exit and every event the layers disagree on. Each thread keeps the filter it last used with its version, as the sampler handle does, so a decision costs one atomic load more than a fixed filter. Only a program with OpAMP on has it.
- **Signals:**
  - Traces off means the `AlwaysOff` sampler, so spans keep their ids for log lines.
  - Logs off means the logs filter is `off`.
  - Metrics off means the periodic reader skips exporting while measurements keep accumulating, so cumulative totals stay right when it comes back on. A Prometheus endpoint keeps answering.
  - *As built:* the switch wraps the exporters oxtel sets up from the environment or a configuration file. Exporters a program adds in a `with_metrics` hook aren't switched, and a sampler a `with_traces` hook sets gives way to the handle.

## Testing

- **Protocol unit tests** against an in-process HTTP fake: sequence numbers and full-state resend, `error_response` with `RetryInfo`, config hash bookkeeping, `APPLIED` and `FAILED`, and the disconnect message.
- **Live reload tests** in oxtel: change the sampler, filters and signals mid-run, and check what's exported before and after.
- **Fuzzing:** two new targets, one decoding `ServerToAgent` from arbitrary bytes and one parsing the remote-config document.
- **Against the reference server:**
  - A new CI job builds opamp-go's example server from a pinned tag and runs it with `-no-tls`. OpAMP is on `:4320/v1/opamp`, its UI on `:4321`.
  - The job runs an example program with the client. It checks that the agent and its description appear on the UI's agent page.
  - *As built:* `examples/opamp/check.sh`, over a WebSocket. The example server forgets an agent when its connection closes, which over plain HTTP is after every request, so a second instance over HTTP is checked in the server's log instead: its description, health, `APPLIED` status and effective config.
  - It pushes a config through the UI's `/save_config` and checks that the status turns `APPLIED`, the effective config changes, and the program's exported spans follow the new sampler.
  - The job gates merges once it's added to branch protection.

## Not in the first version

- Packages, restart commands and connection-settings offers.
- Reporting own telemetry to server-chosen destinations.
- Custom messages.
- Available components.
