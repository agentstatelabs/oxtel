//! The protocol apart from any transport: what to report next, and what a
//! server's message changes.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::describe::key_value;
use crate::proto::{self, AgentCapabilities as Cap, RemoteConfigStatuses, ServerErrorResponseType};
use crate::{Agent, Health, RemoteConfig};

/// What the client can do: report status, health and the effective
/// config, take remote config and report how it went, and send
/// heartbeats. It takes no packages, connection settings or restart
/// commands.
pub(crate) const CAPABILITIES: u64 = Cap::ReportsStatus as u64
    | Cap::AcceptsRemoteConfig as u64
    | Cap::ReportsEffectiveConfig as u64
    | Cap::ReportsHealth as u64
    | Cap::ReportsRemoteConfig as u64
    | Cap::ReportsHeartbeat as u64;

/// The config map entries the client reads, in order: `""` is what
/// opamp-go's example server sends.
const CONFIG_KEYS: [&str; 2] = ["", "oxtel"];

pub(crate) struct Protocol {
    uid: Vec<u8>,
    seq: u64,
    description: proto::AgentDescription,
    agent: Arc<dyn Agent>,
    /// When the client started, in nanoseconds since the epoch.
    started: u64,
    /// The next message carries everything, not only what changed.
    full_state: bool,
    /// What the server last heard, to send only what changed. Health is
    /// kept without its times, which change with every report.
    sent_health: Option<proto::ComponentHealth>,
    sent_effective: Option<String>,
    sent_remote_status: Option<proto::RemoteConfigStatus>,
    remote_status: proto::RemoteConfigStatus,
    /// The heartbeat interval the server asked for: `Some(None)` when it
    /// turned heartbeats off.
    server_heartbeat: Option<Option<Duration>>,
}

/// What a server's message asks of the client.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Outcome {
    /// Report status now rather than at the next heartbeat: the server
    /// asked for everything, or a remote config was applied or refused.
    pub(crate) report_now: bool,
    /// The server is overloaded: come back after this long, or after a
    /// backoff of the client's own if the server didn't say.
    pub(crate) retry_after: Option<Option<Duration>>,
    /// The server refused the last message, saying why.
    pub(crate) refused: Option<String>,
    /// What applying a remote config did.
    pub(crate) applied: Option<Result<(), String>>,
}

impl Protocol {
    pub(crate) fn new(
        uid: [u8; 16],
        description: proto::AgentDescription,
        agent: Arc<dyn Agent>,
    ) -> Self {
        Protocol {
            uid: uid.to_vec(),
            seq: 0,
            description,
            agent,
            started: unix_nanos(SystemTime::now()),
            full_state: true,
            sent_health: None,
            sent_effective: None,
            sent_remote_status: None,
            remote_status: proto::RemoteConfigStatus::default(),
            server_heartbeat: None,
        }
    }

    #[cfg_attr(not(feature = "websocket"), allow(dead_code))]
    pub(crate) fn instance_uid(&self) -> &[u8] {
        &self.uid
    }

    /// How often to send a heartbeat: the server's interval if it asked
    /// for one, else `configured`. `None` when the server turned them off.
    pub(crate) fn heartbeat(&self, configured: Duration) -> Option<Duration> {
        match self.server_heartbeat {
            None => Some(configured),
            Some(None) => None,
            Some(Some(interval)) => Some(interval.max(Duration::from_secs(1))),
        }
    }

    /// The server may have missed what was sent last, such as after a
    /// failed send or on a new connection: send everything next time.
    pub(crate) fn resend_full_state(&mut self) {
        self.full_state = true;
    }

    /// The next status report, carrying what changed since the last one,
    /// or everything when the server needs it. Without changes, a
    /// heartbeat carries only the instance uid, or with `heartbeat` false
    /// there's nothing to send.
    pub(crate) fn report(&mut self, heartbeat: bool) -> Option<proto::AgentToServer> {
        let full = self.full_state;
        let mut message = proto::AgentToServer {
            instance_uid: self.uid.clone(),
            capabilities: CAPABILITIES,
            ..Default::default()
        };
        let mut changed = full;
        if full {
            message.agent_description = Some(self.description.clone());
        }

        let health = health(&self.agent.health());
        if full || self.sent_health.as_ref() != Some(&health) {
            let mut stamped = health.clone();
            stamp(&mut stamped, self.started, unix_nanos(SystemTime::now()));
            message.health = Some(stamped);
            self.sent_health = Some(health);
            changed = true;
        }

        let effective = self.agent.effective().to_yaml();
        if full || self.sent_effective.as_deref() != Some(effective.as_str()) {
            message.effective_config = Some(proto::EffectiveConfig {
                config_map: Some(proto::AgentConfigMap {
                    config_map: [(
                        String::new(),
                        proto::AgentConfigObject {
                            body: effective.clone().into_bytes(),
                            content_type: "text/yaml".into(),
                            role: String::new(),
                        },
                    )]
                    .into(),
                }),
            });
            self.sent_effective = Some(effective);
            changed = true;
        }

        if full || self.sent_remote_status.as_ref() != Some(&self.remote_status) {
            message.remote_config_status = Some(self.remote_status.clone());
            self.sent_remote_status = Some(self.remote_status.clone());
            changed = true;
        }

        if !changed && !heartbeat {
            return None;
        }
        message.sequence_num = self.next_seq();
        self.full_state = false;
        Some(message)
    }

    /// The last message, telling the server the client is going away.
    pub(crate) fn disconnect(&mut self) -> proto::AgentToServer {
        proto::AgentToServer {
            instance_uid: self.uid.clone(),
            sequence_num: self.next_seq(),
            capabilities: CAPABILITIES,
            agent_disconnect: Some(proto::AgentDisconnect {}),
            ..Default::default()
        }
    }

    fn next_seq(&mut self) -> u64 {
        let seq = self.seq;
        self.seq += 1;
        seq
    }

    /// Take in a server's message. Nothing in it is reported back unless
    /// it changed something the server should hear about, since replying
    /// to every message could loop.
    pub(crate) fn receive(&mut self, message: proto::ServerToAgent) -> Outcome {
        let mut outcome = Outcome::default();
        if !message.instance_uid.is_empty() && message.instance_uid != self.uid {
            // Meant for another agent sharing the connection.
            return outcome;
        }
        if let Some(error) = message.error_response {
            // The server didn't take the last message, so whatever it
            // carried has to go again.
            self.full_state = true;
            match ServerErrorResponseType::try_from(error.r#type) {
                Ok(ServerErrorResponseType::Unavailable) => {
                    outcome.retry_after = Some(error.details.map(
                        |proto::server_error_response::Details::RetryInfo(retry)| {
                            Duration::from_nanos(retry.retry_after_nanoseconds)
                        },
                    ));
                }
                _ => {
                    outcome.refused = Some(if error.error_message.is_empty() {
                        "the server gave no reason".into()
                    } else {
                        error.error_message
                    });
                }
            }
            return outcome;
        }
        if let Some(identification) = message.agent_identification
            && identification.new_instance_uid.len() == 16
            && identification.new_instance_uid != self.uid
        {
            self.uid = identification.new_instance_uid;
            self.full_state = true;
            outcome.report_now = true;
        }
        if message.flags & proto::ServerToAgentFlags::ReportFullState as u64 != 0 {
            self.full_state = true;
            outcome.report_now = true;
        }
        if let Some(opamp) = message.connection_settings.and_then(|c| c.opamp) {
            // Only the heartbeat interval: the client takes no other
            // connection settings from the server.
            let seconds = opamp.heartbeat_interval_seconds;
            self.server_heartbeat = Some((seconds > 0).then(|| Duration::from_secs(seconds)));
        }
        if let Some(remote) = message.remote_config
            && let Some(applied) = self.take_remote_config(remote)
        {
            outcome.applied = Some(applied);
            outcome.report_now = true;
        }
        outcome
    }

    /// Apply a remote config the client hasn't seen yet, and note how it
    /// went for the next report. `None` if it was seen already.
    fn take_remote_config(
        &mut self,
        remote: proto::AgentRemoteConfig,
    ) -> Option<Result<(), String>> {
        if !remote.config_hash.is_empty()
            && remote.config_hash == self.remote_status.last_remote_config_hash
        {
            return None;
        }
        let result = config_document(remote.config)
            .and_then(|document| {
                RemoteConfig::parse(&document).map_err(|e| format!("the configuration {e}"))
            })
            .and_then(|config| self.agent.apply(&config));
        self.remote_status = match &result {
            Ok(()) => proto::RemoteConfigStatus {
                last_remote_config_hash: remote.config_hash,
                status: RemoteConfigStatuses::Applied as i32,
                error_message: String::new(),
            },
            Err(reason) => proto::RemoteConfigStatus {
                last_remote_config_hash: remote.config_hash,
                status: RemoteConfigStatuses::Failed as i32,
                error_message: reason.clone(),
            },
        };
        Some(result)
    }
}

/// The document in the config map's `""` or `oxtel` entry. An empty map
/// is an empty document, undoing every remote change.
fn config_document(config: Option<proto::AgentConfigMap>) -> Result<String, String> {
    let map = config.map(|c| c.config_map).unwrap_or_default();
    for key in CONFIG_KEYS {
        if let Some(object) = map.get(key) {
            return String::from_utf8(object.body.clone())
                .map_err(|_| "the configuration isn't UTF-8 text".to_string());
        }
    }
    if map.is_empty() {
        return Ok(String::new());
    }
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    Err(format!(
        "the configuration has no `oxtel` or `\"\"` entry, only {}",
        keys.iter()
            .map(|k| format!("{k:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// `health` as OpAMP has it, without its times.
fn health(health: &Health) -> proto::ComponentHealth {
    proto::ComponentHealth {
        healthy: health.healthy,
        start_time_unix_nano: 0,
        last_error: health.last_error.clone(),
        status: health.status.clone(),
        status_time_unix_nano: 0,
        component_health_map: health
            .components
            .iter()
            .map(|(name, part)| (name.clone(), self::health(part)))
            .collect(),
        attributes: health.attributes.iter().map(key_value).collect(),
    }
}

/// Every part has run since the client started, and was seen now.
fn stamp(health: &mut proto::ComponentHealth, started: u64, now: u64) {
    health.start_time_unix_nano = started;
    health.status_time_unix_nano = now;
    for part in health.component_health_map.values_mut() {
        stamp(part, started, now);
    }
}

fn unix_nanos(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use oxtel_sdk::trace::Sampler;

    use super::*;

    /// An agent whose settings are whatever was last applied, and whose
    /// health the test sets.
    #[derive(Default)]
    struct TestAgent {
        settings: Mutex<RemoteConfig>,
        applied: Mutex<Vec<RemoteConfig>>,
        health: Mutex<Option<Health>>,
        refuse: Mutex<Option<String>>,
    }

    impl Agent for TestAgent {
        fn apply(&self, config: &RemoteConfig) -> Result<(), String> {
            if let Some(reason) = self.refuse.lock().unwrap().clone() {
                return Err(reason);
            }
            self.applied.lock().unwrap().push(config.clone());
            *self.settings.lock().unwrap() = config.clone();
            Ok(())
        }
        fn effective(&self) -> RemoteConfig {
            self.settings.lock().unwrap().clone()
        }
        fn health(&self) -> Health {
            self.health.lock().unwrap().clone().unwrap_or_default()
        }
    }

    const UID: [u8; 16] = [7; 16];

    fn protocol() -> (Protocol, Arc<TestAgent>) {
        let agent = Arc::new(TestAgent::default());
        let description = proto::AgentDescription {
            identifying_attributes: vec![key_value(&oxtel_sdk::KeyValue::new(
                "service.name",
                "checkout",
            ))],
            non_identifying_attributes: Vec::new(),
        };
        let p = Protocol::new(UID, description, agent.clone());
        (p, agent)
    }

    fn remote(entries: &[(&str, &str)], hash: &[u8]) -> proto::ServerToAgent {
        let config_map: HashMap<String, proto::AgentConfigObject> = entries
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    proto::AgentConfigObject {
                        body: v.as_bytes().to_vec(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        proto::ServerToAgent {
            instance_uid: UID.to_vec(),
            remote_config: Some(proto::AgentRemoteConfig {
                config: Some(proto::AgentConfigMap { config_map }),
                config_hash: hash.to_vec(),
            }),
            ..Default::default()
        }
    }

    fn status(message: &proto::AgentToServer) -> (Vec<u8>, i32, String) {
        let s = message.remote_config_status.clone().unwrap();
        (s.last_remote_config_hash, s.status, s.error_message)
    }

    #[test]
    fn the_first_message_carries_everything() {
        let (mut p, _) = protocol();
        let first = p.report(true).unwrap();
        assert_eq!(first.instance_uid, UID);
        assert_eq!(first.sequence_num, 0);
        assert_eq!(first.capabilities, CAPABILITIES);
        assert!(first.agent_description.is_some());
        let health = first.health.unwrap();
        assert!(health.healthy);
        assert!(health.start_time_unix_nano > 0);
        assert!(first.effective_config.is_some());
        assert_eq!(
            first.remote_config_status.unwrap().status,
            RemoteConfigStatuses::Unset as i32
        );
    }

    #[test]
    fn later_messages_carry_only_what_changed() {
        let (mut p, agent) = protocol();
        p.report(true).unwrap();
        // Nothing changed: a heartbeat is the uid alone, and otherwise
        // there's nothing to send.
        assert!(p.report(false).is_none());
        let beat = p.report(true).unwrap();
        assert_eq!(beat.sequence_num, 1);
        assert_eq!(beat.agent_description, None);
        assert_eq!(beat.health, None);
        assert_eq!(beat.effective_config, None);
        assert_eq!(beat.remote_config_status, None);

        *agent.health.lock().unwrap() = Some(Health::down("collector unreachable"));
        let report = p.report(false).unwrap();
        assert_eq!(report.sequence_num, 2);
        assert_eq!(report.health.unwrap().last_error, "collector unreachable");
        assert_eq!(report.effective_config, None);
    }

    #[test]
    fn the_server_can_ask_for_everything_again() {
        let (mut p, _) = protocol();
        p.report(true).unwrap();
        let outcome = p.receive(proto::ServerToAgent {
            flags: proto::ServerToAgentFlags::ReportFullState as u64,
            ..Default::default()
        });
        assert!(outcome.report_now);
        let full = p.report(false).unwrap();
        assert!(full.agent_description.is_some() && full.health.is_some());
    }

    #[test]
    fn a_remote_config_is_applied_once_and_reported() {
        let (mut p, agent) = protocol();
        p.report(true).unwrap();
        let outcome = p.receive(remote(&[("", "sampler: always_off")], b"h1"));
        assert_eq!(outcome.applied, Some(Ok(())));
        assert!(outcome.report_now);
        assert_eq!(
            agent.applied.lock().unwrap()[0].sampler,
            Some(Sampler::AlwaysOff)
        );
        let report = p.report(false).unwrap();
        assert_eq!(
            status(&report),
            (
                b"h1".to_vec(),
                RemoteConfigStatuses::Applied as i32,
                String::new()
            )
        );
        let effective = report.effective_config.unwrap().config_map.unwrap();
        assert_eq!(effective.config_map[""].body, b"sampler: always_off\n");

        // The same config again changes nothing, and isn't answered.
        let again = p.receive(remote(&[("", "sampler: always_off")], b"h1"));
        assert_eq!(again, Outcome::default());
        assert_eq!(agent.applied.lock().unwrap().len(), 1);
        assert!(p.report(false).is_none());
    }

    #[test]
    fn the_oxtel_entry_is_read_when_there_is_no_empty_key() {
        let (mut p, agent) = protocol();
        let outcome = p.receive(remote(&[("oxtel", "logs_filter: warn")], b"h"));
        assert_eq!(outcome.applied, Some(Ok(())));
        assert_eq!(
            agent.applied.lock().unwrap()[0].logs_filter.as_deref(),
            Some("warn")
        );
        // An empty map undoes every remote change.
        p.receive(remote(&[], b"h2"));
        assert_eq!(agent.applied.lock().unwrap()[1], RemoteConfig::default());
    }

    #[test]
    fn a_bad_config_fails_with_its_reason_and_changes_nothing() {
        let (mut p, agent) = protocol();
        p.report(true).unwrap();
        let outcome = p.receive(remote(&[("", "endpoint: http://elsewhere")], b"bad"));
        let reason = outcome.applied.unwrap().unwrap_err();
        assert!(reason.contains("no setting `endpoint`"), "{reason}");
        assert!(agent.applied.lock().unwrap().is_empty());
        let (hash, status_code, message) = status(&p.report(false).unwrap());
        assert_eq!(hash, b"bad");
        assert_eq!(status_code, RemoteConfigStatuses::Failed as i32);
        assert_eq!(message, reason);

        let other = p.receive(remote(&[("collector.yaml", "x: 1")], b"other"));
        let reason = other.applied.unwrap().unwrap_err();
        assert!(reason.contains("only \"collector.yaml\""), "{reason}");

        *agent.refuse.lock().unwrap() = Some("the traces filter doesn't parse".into());
        let refused = p.receive(remote(&[("", "traces_filter: '=='")], b"r"));
        assert_eq!(
            refused.applied,
            Some(Err("the traces filter doesn't parse".into()))
        );
    }

    #[test]
    fn an_overloaded_server_says_when_to_come_back() {
        let (mut p, _) = protocol();
        p.report(true).unwrap();
        let outcome = p.receive(proto::ServerToAgent {
            error_response: Some(proto::ServerErrorResponse {
                r#type: ServerErrorResponseType::Unavailable as i32,
                error_message: "busy".into(),
                details: Some(proto::server_error_response::Details::RetryInfo(
                    proto::RetryInfo {
                        retry_after_nanoseconds: 45_000_000_000,
                    },
                )),
            }),
            ..Default::default()
        });
        assert_eq!(outcome.retry_after, Some(Some(Duration::from_secs(45))));
        // What was refused goes again in full.
        assert!(p.report(false).unwrap().agent_description.is_some());

        let refused = p.receive(proto::ServerToAgent {
            error_response: Some(proto::ServerErrorResponse {
                r#type: ServerErrorResponseType::BadRequest as i32,
                ..Default::default()
            }),
            ..Default::default()
        });
        assert_eq!(
            refused.refused.as_deref(),
            Some("the server gave no reason")
        );
    }

    #[test]
    fn a_new_instance_uid_from_the_server_is_used_from_then_on() {
        let (mut p, _) = protocol();
        p.report(true).unwrap();
        let outcome = p.receive(proto::ServerToAgent {
            agent_identification: Some(proto::AgentIdentification {
                new_instance_uid: vec![9; 16],
            }),
            ..Default::default()
        });
        assert!(outcome.report_now);
        let next = p.report(false).unwrap();
        assert_eq!(next.instance_uid, vec![9; 16]);
        assert!(next.agent_description.is_some());
        // Messages for the old uid are now someone else's.
        assert_eq!(
            p.receive(remote(&[("", "sampler: always_on")], b"x")),
            Outcome::default()
        );
    }

    #[test]
    fn the_server_can_set_or_stop_heartbeats() {
        let (mut p, _) = protocol();
        let configured = Duration::from_secs(30);
        assert_eq!(p.heartbeat(configured), Some(configured));
        let offer = |seconds| proto::ServerToAgent {
            connection_settings: Some(proto::ConnectionSettingsOffers {
                opamp: Some(proto::OpAmpConnectionSettings {
                    heartbeat_interval_seconds: seconds,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        p.receive(offer(5));
        assert_eq!(p.heartbeat(configured), Some(Duration::from_secs(5)));
        p.receive(offer(0));
        assert_eq!(p.heartbeat(configured), None);
    }

    #[test]
    fn the_disconnect_message_says_goodbye() {
        let (mut p, _) = protocol();
        p.report(true).unwrap();
        let bye = p.disconnect();
        assert_eq!(bye.sequence_num, 1);
        assert!(bye.agent_disconnect.is_some());
        assert_eq!(bye.instance_uid, UID);
    }
}
