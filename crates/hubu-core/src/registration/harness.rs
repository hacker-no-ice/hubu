//! Labels shared by registration clients and the server.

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
) -> serde_json::Value {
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
