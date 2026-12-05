//! Who the program is, in OpAMP's terms: its instance uid and its agent
//! description, from the resource.

use std::time::{SystemTime, UNIX_EPOCH};

use oxtel_sdk::{KeyValue, Resource, Value};

use crate::proto;

/// The resource attributes that identify the program. The rest describe
/// where it runs.
const IDENTIFYING: &[&str] = &[
    "service.name",
    "service.namespace",
    "service.version",
    "service.instance.id",
];

/// The instance uid: `service.instance.id` as 16 bytes when it's a UUID,
/// as oxtel's own is, so OpAMP and the telemetry name the instance the
/// same way. Otherwise a new UUIDv7.
pub(crate) fn instance_uid(resource: &Resource) -> [u8; 16] {
    match resource.get("service.instance.id") {
        Some(Value::String(id)) => parse_uuid(id).unwrap_or_else(uuid_v7),
        _ => uuid_v7(),
    }
}

/// The agent description: the identifying attributes, then the rest of
/// the resource.
pub(crate) fn description(resource: &Resource) -> proto::AgentDescription {
    let (identifying, rest): (Vec<&KeyValue>, Vec<&KeyValue>) = resource
        .attributes()
        .iter()
        .partition(|kv| IDENTIFYING.contains(&kv.key.as_ref()));
    proto::AgentDescription {
        identifying_attributes: identifying.into_iter().map(key_value).collect(),
        non_identifying_attributes: rest.into_iter().map(key_value).collect(),
    }
}

pub(crate) fn key_value(kv: &KeyValue) -> proto::KeyValue {
    proto::KeyValue {
        key: kv.key.to_string(),
        value: Some(any_value(&kv.value)),
    }
}

fn any_value(value: &Value) -> proto::AnyValue {
    use proto::any_value::Value as V;
    let value = match value {
        Value::Bool(b) => V::BoolValue(*b),
        Value::I64(i) => V::IntValue(*i),
        Value::F64(f) => V::DoubleValue(*f),
        Value::String(s) => V::StringValue(s.to_string()),
        Value::Bytes(b) => V::BytesValue(b.clone()),
        Value::Array(items) => V::ArrayValue(proto::ArrayValue {
            values: items.iter().map(any_value).collect(),
        }),
        Value::Map(entries) => V::KvlistValue(proto::KeyValueList {
            values: entries.iter().map(key_value).collect(),
        }),
    };
    proto::AnyValue { value: Some(value) }
}

/// The 16 bytes of a UUID in its canonical text form.
fn parse_uuid(text: &str) -> Option<[u8; 16]> {
    let text = text.trim();
    let groups: Vec<&str> = text.split('-').collect();
    if groups.iter().map(|g| g.len()).collect::<Vec<_>>() != [8, 4, 4, 4, 12] {
        return None;
    }
    let hex: String = groups.concat();
    let mut bytes = [0u8; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(bytes)
}

/// `uid` in the canonical UUID form, for the `OpAMP-Instance-UID` header.
pub(crate) fn uuid_text(uid: &[u8]) -> String {
    let hex: String = uid.iter().map(|b| format!("{b:02x}")).collect();
    if hex.len() != 32 {
        return hex;
    }
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// A new UUIDv7, as the specification recommends for instance uids: the
/// time in milliseconds, then random bits.
fn uuid_v7() -> [u8; 16] {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut b = fastrand::u128(..).to_be_bytes();
    b[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
    b[6] = (b[6] & 0x0f) | 0x70;
    b[8] = (b[8] & 0x3f) | 0x80;
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource(attributes: Vec<KeyValue>) -> Resource {
        let mut b = Resource::builder().without_env().without_detectors();
        for kv in attributes {
            b = b.with_attribute(kv);
        }
        b.build()
    }

    #[test]
    fn the_instance_uid_is_the_service_instance_id() {
        let r = resource(vec![KeyValue::new(
            "service.instance.id",
            "f81d4fae-7dec-11d0-a765-00a0c91e6bf6",
        )]);
        let uid = instance_uid(&r);
        assert_eq!(uuid_text(&uid), "f81d4fae-7dec-11d0-a765-00a0c91e6bf6");
    }

    #[test]
    fn an_instance_id_that_isnt_a_uuid_gets_a_uuid_v7() {
        let r = resource(vec![KeyValue::new("service.instance.id", "pod-7")]);
        let uid = instance_uid(&r);
        assert_eq!(uid[6] >> 4, 7, "version 7");
        assert_eq!(uid[8] >> 6, 0b10, "the RFC variant");
        assert_ne!(instance_uid(&r), uid, "random");
    }

    #[test]
    fn identifying_attributes_come_apart_from_the_rest() {
        let r = resource(vec![
            KeyValue::new("service.name", "checkout"),
            KeyValue::new("service.version", "1.2.0"),
            KeyValue::new("host.name", "box"),
            KeyValue::new("process.pid", 42i64),
        ]);
        let d = description(&r);
        let keys = |kvs: &[proto::KeyValue]| -> Vec<String> {
            kvs.iter().map(|kv| kv.key.clone()).collect()
        };
        let identifying = keys(&d.identifying_attributes);
        assert!(identifying.contains(&"service.name".to_string()));
        assert!(identifying.contains(&"service.version".to_string()));
        let rest = keys(&d.non_identifying_attributes);
        assert!(rest.contains(&"host.name".to_string()));
        assert!(rest.contains(&"process.pid".to_string()));
        assert!(!rest.iter().any(|k| k.starts_with("service.")));
    }

    #[test]
    fn malformed_uuids_are_refused() {
        for text in [
            "",
            "f81d4fae7dec11d0a76500a0c91e6bf6",
            "f81d4fae-7dec-11d0-a765-00a0c91e6bfz",
            "f81d4fae-7dec-11d0-a765-00a0c91e6bf",
        ] {
            assert_eq!(parse_uuid(text), None, "{text:?}");
        }
    }
}
