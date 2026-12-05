//! What the client asks of the program: to apply a remote configuration,
//! the settings in force, and how its telemetry is doing.

use std::collections::BTreeMap;

use oxtel_sdk::KeyValue;

use crate::RemoteConfig;

/// The program's side of OpAMP. The client calls these from its own
/// thread: [`apply`](Agent::apply) when the server sends a configuration,
/// and the other two each time it reports status.
///
/// oxtel's `opamp` feature implements this over its pipelines; implement
/// it yourself to wire the client up another way.
pub trait Agent: Send + Sync + 'static {
    /// Apply `config`, all or nothing: change every setting it names (and
    /// put back the program's own for those it leaves out), or change none
    /// and say why. The reason goes to the server in the remote config
    /// status.
    fn apply(&self, config: &RemoteConfig) -> Result<(), String>;

    /// The settings in force now, with every setting the program supports
    /// set. Reported as the effective config.
    fn effective(&self) -> RemoteConfig;

    /// How the program's telemetry is doing.
    fn health(&self) -> Health;
}

/// The health of the program, or of one of its parts, as OpAMP reports
/// it.
///
/// ```
/// use oxtel_opamp::Health;
///
/// let health = Health::down("traces: 12 spans failed to export since the last report")
///     .with_component("traces", Health::down("12 spans failed to export"))
///     .with_component("metrics", Health::up());
/// assert!(!health.healthy);
/// ```
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Health {
    /// Whether it's working.
    pub healthy: bool,
    /// What's wrong, when it isn't; empty otherwise.
    pub last_error: String,
    /// A short word for its state, in the program's own terms, if any.
    pub status: String,
    /// Its parts, by name.
    pub components: BTreeMap<String, Health>,
    /// More about it, such as counts.
    pub attributes: Vec<KeyValue>,
}

impl Health {
    /// Healthy.
    pub fn up() -> Self {
        Health {
            healthy: true,
            last_error: String::new(),
            status: String::new(),
            components: BTreeMap::new(),
            attributes: Vec::new(),
        }
    }

    /// Unhealthy, because of `error`.
    pub fn down(error: impl Into<String>) -> Self {
        Health {
            healthy: false,
            last_error: error.into(),
            ..Health::up()
        }
    }

    /// With a status word.
    pub fn with_status(mut self, status: impl Into<String>) -> Self {
        self.status = status.into();
        self
    }

    /// With a part's health.
    pub fn with_component(mut self, name: impl Into<String>, health: Health) -> Self {
        self.components.insert(name.into(), health);
        self
    }

    /// With an attribute.
    pub fn with_attribute(mut self, attribute: KeyValue) -> Self {
        self.attributes.push(attribute);
        self
    }
}

impl Default for Health {
    /// Healthy.
    fn default() -> Self {
        Health::up()
    }
}
