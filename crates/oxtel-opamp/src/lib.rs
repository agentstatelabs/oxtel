//! An [OpAMP](https://opentelemetry.io/docs/specs/opamp/) client for
//! oxtel: it tells a management server what the program is and how its
//! telemetry is doing, and takes from the server the settings it may
//! change while the program runs: the sampler, the trace and log filters,
//! and which signals are exported.
//!
//! Most programs turn it on through oxtel's `opamp` feature by setting
//! `OXTEL_OPAMP_ENDPOINT`, which wires it to the pipelines. This crate is
//! the client itself, for wiring it up another way: implement [`Agent`]
//! and [start](OpampClientBuilder::start) an [`OpampClient`].
//!
//! - **Transports:** plain HTTP (`http://`, `https://`), polling at each
//!   heartbeat, 30 s unless the server asks for another interval; and,
//!   with the `websocket` feature, a WebSocket (`ws://`, `wss://`) the
//!   server can push a new configuration down at once. There's no async
//!   runtime: the client has one thread, `oxtel-opamp`.
//! - **What it reports:** the instance uid (the resource's
//!   `service.instance.id`, when that's a UUID), the agent description
//!   (the `service.*` attributes identify the program; the rest of the
//!   resource describes where it runs), health, the effective
//!   configuration, and how the last remote configuration went. After the
//!   first message, it sends only what changed.
//! - **What it accepts:** a [`RemoteConfig`] document in the config map's
//!   `""` or `oxtel` entry, applied all or nothing. Endpoints, headers and
//!   credentials can't be changed remotely, so a server can't redirect
//!   telemetry or read secrets. It takes no packages, connection settings
//!   or restart commands.
//! - **When things go wrong:** connection failures are retried with
//!   exponential backoff and jitter; an overloaded server's `Retry-After`
//!   is honoured, waiting at least 30 s. The program's log hears once when
//!   the server can't be reached and once when it's back, as warnings
//!   with the target `oxtel`.
//! - **On shutdown,** dropping the client tells the server it's going
//!   away.

mod agent;
mod client;
mod config;
mod describe;
mod http;
pub mod proto;
mod protocol;
mod transport;
#[cfg(feature = "websocket")]
mod ws;

pub use agent::{Agent, Health};
pub use client::{Error, OpampClient, OpampClientBuilder};
pub use config::{RemoteConfig, sampler_name};
pub use transport::parse_headers;

/// For the fuzz targets: not part of the API.
#[doc(hidden)]
pub mod fuzzing {
    use std::sync::Arc;

    use crate::{Agent, Health, RemoteConfig};

    struct Accepts;

    impl Agent for Accepts {
        fn apply(&self, _: &RemoteConfig) -> Result<(), String> {
            Ok(())
        }
        fn effective(&self) -> RemoteConfig {
            RemoteConfig::default()
        }
        fn health(&self) -> Health {
            Health::up()
        }
    }

    /// Read `bytes` as a server's message, as an HTTP response body and
    /// as a WebSocket message, and take it in as the client would, then
    /// report. Never panics, whatever the bytes.
    pub fn server_message(bytes: &[u8]) {
        use prost::Message;
        let mut protocol = crate::protocol::Protocol::new(
            [1; 16],
            crate::proto::AgentDescription::default(),
            Arc::new(Accepts),
        );
        if let Ok(message) = crate::proto::ServerToAgent::decode(bytes) {
            let _ = protocol.receive(message);
            let _ = protocol.report(true);
        }
        #[cfg(feature = "websocket")]
        if let Ok(message) = crate::ws::decode(bytes) {
            let _ = protocol.receive(message);
            let _ = protocol.report(true);
        }
    }
}
