//! A service an OpAMP server can see, and reconfigure while it runs: its
//! sampling, its log levels and which signals it exports. It handles an
//! order every 200 ms, in a span, until it's stopped.
//!
//! Start opamp-go's example server (in its `internal/examples` directory,
//! `go run ./server -no-tls`): it takes OpAMP on port 4320 and lists the
//! programs reporting to it on <http://localhost:4321>. Then:
//!
//! ```bash
//! OTEL_TRACES_EXPORTER=console cargo run -p oxtel-examples --example opamp
//! ```
//!
//! The service shows up on that page, with its resource attributes and
//! health. Send it `sampler: always_off` from its page, and the spans stop;
//! `logs_filter: warn`, and only the warnings are left; an empty
//! configuration, and it's back as it started.
//!
//! A program of your own needs `opamp-websocket` for a `ws://` server, or
//! just `opamp` for `http://`:
//!
//! ```toml
//! [dependencies]
//! oxtel = { version = "0.4", features = ["opamp-websocket"] }
//! tracing = "0.1"
//! ```

use std::time::Duration;

fn main() -> Result<(), oxtel::Error> {
    // ANCHOR: setup
    // OXTEL_OPAMP_ENDPOINT, if set, names another server.
    let _telemetry = oxtel::builder()
        .with_default_service_name("orders")
        .with_opamp("ws://localhost:4320/v1/opamp")
        .install()?;
    // ANCHOR_END: setup

    for order in 1..=u32::MAX {
        tracing::info_span!("order", order.id = order).in_scope(|| {
            tracing::info!("order placed");
            if order % 5 == 0 {
                tracing::warn!("payment provider slow");
            }
        });
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}
