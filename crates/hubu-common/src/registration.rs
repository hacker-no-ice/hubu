//! Labels and fingerprints shared by registration clients and the server.
//!
//! The owner CLI, the Hubu API and the Hubu MCP server build the same
//! identity payloads from these helpers, so a role registered by one resolves
//! to the same agent when another registers it.
use std::collections::BTreeMap;

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Protocol named in every registration payload.
pub const REGISTRATION_PROTOCOL_VERSION: &str = "hubu-agent-registration-v1";
/// Prefix of identity and version fingerprints.
pub const FINGERPRINT_PREFIX: &str = "sha256:";

/// Slugs are used as path components, MCP entry names, and reported harness IDs.
pub fn valid_registration_slug(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value.as_bytes()[0].is_ascii_lowercase()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub fn role_display_name(harness: &str, role: &str) -> String {
    format!("{harness}/{role}")
}

/// Only role-less Codex registrations use the original v0.3.0 payload.
pub fn identity_payload(
    protocol: &str,
    owner: &str,
    name: &str,
    role_harness: Option<&str>,
) -> Value {
    let mut payload = serde_json::json!({
        "protocol_version": protocol,
        "owner": {"type":"hubu_user","pub_id":owner},
        "agent_name":name,
        "agent_kind":"codex_agent",
    });
    if let Some(harness) = role_harness {
        payload["harness"] = harness.into();
        payload["role"] = name.into();
        payload["agent_name"] = role_display_name(harness, name).into();
        payload["agent_kind"] = "harness_agent".into();
    }
    payload
}

/// `sha256:<hex>` of the payload as `canonical_json_v1`: object keys sorted at
/// every level, no insignificant whitespace.
pub fn fingerprint_payload(payload: &Value) -> String {
    let canonical =
        serde_json::to_string(&canonical_value(payload)).expect("canonical JSON serializes");
    let digest = Sha256::digest(canonical.as_bytes());
    let mut out = String::with_capacity(FINGERPRINT_PREFIX.len() + 64);
    out.push_str(FINGERPRINT_PREFIX);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonical_value).collect()),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, value)| (key.clone(), canonical_value(value)))
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        _ => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fingerprint_ignores_key_order() {
        let a = json!({"b": 1, "a": {"y": [1, {"d": 2, "c": 3}], "x": "v"}});
        let b = json!({"a": {"x": "v", "y": [1, {"c": 3, "d": 2}]}, "b": 1});
        assert_eq!(fingerprint_payload(&a), fingerprint_payload(&b));
        assert!(fingerprint_payload(&a).starts_with(FINGERPRINT_PREFIX));
        assert_eq!(fingerprint_payload(&a).len(), FINGERPRINT_PREFIX.len() + 64);
    }

    #[test]
    fn named_roles_get_the_harness_agent_payload() {
        let payload = identity_payload(
            REGISTRATION_PROTOCOL_VERSION,
            "usr_1",
            "design",
            Some("claude"),
        );
        assert_eq!(payload["agent_name"], "claude/design");
        assert_eq!(payload["agent_kind"], "harness_agent");
        assert_eq!(payload["role"], "design");
        let legacy = identity_payload(REGISTRATION_PROTOCOL_VERSION, "usr_1", "codex-hubu", None);
        assert_eq!(legacy["agent_kind"], "codex_agent");
        assert!(legacy.get("harness").is_none());
    }
}
