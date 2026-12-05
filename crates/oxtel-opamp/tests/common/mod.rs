//! What the client tests share: an agent that records what it's asked,
//! and a way to wait for something to happen.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxtel_opamp::{Agent, Health, RemoteConfig, proto};
use oxtel_sdk::{KeyValue, Resource};

pub const INSTANCE_ID: &str = "f81d4fae-7dec-11d0-a765-00a0c91e6bf6";

/// An agent whose settings are whatever was applied last.
#[derive(Clone, Default)]
pub struct TestAgent {
    pub applied: Arc<Mutex<Vec<RemoteConfig>>>,
}

impl Agent for TestAgent {
    fn apply(&self, config: &RemoteConfig) -> Result<(), String> {
        self.applied.lock().unwrap().push(config.clone());
        Ok(())
    }
    fn effective(&self) -> RemoteConfig {
        self.applied
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
    fn health(&self) -> Health {
        Health::up().with_component("traces", Health::up())
    }
}

pub fn resource(extra: Vec<KeyValue>) -> Resource {
    let mut b = Resource::builder()
        .without_env()
        .without_detectors()
        .with_attribute(KeyValue::new("service.name", "checkout"))
        .with_attribute(KeyValue::new("service.instance.id", INSTANCE_ID))
        .with_attribute(KeyValue::new("host.name", "box"));
    for kv in extra {
        b = b.with_attribute(kv);
    }
    b.build()
}

/// Wait up to 10 s for `done`.
pub fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A server message carrying `document` in the config map's `""` entry.
pub fn config(document: &str, hash: &[u8]) -> proto::ServerToAgent {
    proto::ServerToAgent {
        remote_config: Some(proto::AgentRemoteConfig {
            config: Some(proto::AgentConfigMap {
                config_map: [(
                    String::new(),
                    proto::AgentConfigObject {
                        body: document.as_bytes().to_vec(),
                        content_type: "text/yaml".into(),
                        role: String::new(),
                    },
                )]
                .into(),
            }),
            config_hash: hash.to_vec(),
        }),
        ..Default::default()
    }
}

pub fn attribute<'a>(kvs: &'a [proto::KeyValue], key: &str) -> Option<&'a str> {
    kvs.iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| match kv.value.as_ref()?.value.as_ref()? {
            proto::any_value::Value::StringValue(s) => Some(s.as_str()),
            _ => None,
        })
}

/// Whether `message` reports `hash` applied, with `effective` in force.
pub fn reports_applied(message: &proto::AgentToServer, hash: &[u8], effective: &str) -> bool {
    let applied = message.remote_config_status.as_ref().is_some_and(|s| {
        s.last_remote_config_hash == hash && s.status == proto::RemoteConfigStatuses::Applied as i32
    });
    let in_force = message
        .effective_config
        .as_ref()
        .and_then(|e| e.config_map.as_ref())
        .and_then(|m| m.config_map.get(""))
        .is_some_and(|o| String::from_utf8_lossy(&o.body).contains(effective));
    applied && in_force
}
