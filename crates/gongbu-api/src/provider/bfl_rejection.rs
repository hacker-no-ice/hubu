//! Bounded evidence from a BFL submission refused before a job was accepted.
use serde_json::Value;
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmissionRejection {
    status: u16,
    provider_type: Option<&'static str>,
    provider_field: Option<&'static str>,
}

impl SubmissionRejection {
    pub(super) fn from_response(status: u16, body: &Value) -> Self {
        let mut rejection = Self {
            status,
            provider_type: None,
            provider_field: None,
        };
        if let Some(details) = body.get("detail").and_then(Value::as_array) {
            for detail in details.iter().take(8) {
                if let Some(kind) = allowlisted(detail.get("type"), TYPES) {
                    rejection.provider_type = Some(kind);
                    if detail.pointer("/loc/0").and_then(Value::as_str) == Some("body")
                        && detail.get("loc").is_some_and(Value::is_array)
                    {
                        rejection.provider_field = allowlisted(detail.pointer("/loc/1"), FIELDS);
                    }
                    break;
                }
            }
        }
        rejection
    }
}

impl fmt::Display for SubmissionRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "phase=submission http_status={}", self.status)?;
        if let Some(kind) = self.provider_type {
            write!(f, " provider_type={kind}")?;
        }
        if let Some(field) = self.provider_field {
            write!(f, " provider_field={field}")?;
        }
        Ok(())
    }
}

// Return the static vocabulary entry. No provider-supplied strings, including
// messages, input values and nested locations, can reach the attempt message.
fn allowlisted(value: Option<&Value>, vocabulary: &[&'static str]) -> Option<&'static str> {
    let value = value?.as_str()?;
    vocabulary.iter().copied().find(|entry| *entry == value)
}

const TYPES: &[&str] = &[
    "missing",
    "value_error",
    "literal_error",
    "int_parsing",
    "greater_than",
    "greater_than_equal",
    "less_than",
    "less_than_equal",
    "too_short",
    "too_long",
    "string_too_short",
    "string_too_long",
    "type_error.integer",
    "value_error.missing",
];
const FIELDS: &[&str] = &[
    "prompt",
    "input_image",
    "input_image_2",
    "input_image_3",
    "input_image_4",
    "images",
    "width",
    "height",
    "resolution",
    "aspect_ratio",
    "safety_tolerance",
    "output_format",
    "seed",
    "grounding",
    "steps",
    "guidance",
];

/// Only retain compact correlation formats. An arbitrary slug in a request-ID
/// slot can just as easily be a prompt, image data or a credential.
pub(super) fn safe_request_id(id: &str, input: &Value) -> bool {
    let value = id
        .strip_prefix("bfl-req-")
        .or_else(|| id.strip_prefix("req-"))
        .unwrap_or(id);
    let recognized = (value.len() == 36 && uuid::Uuid::try_parse(value).is_ok())
        || (value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        || (id != value
            && !value.is_empty()
            && value.len() <= 20
            && value.bytes().all(|b| b.is_ascii_digit()));
    recognized && !contains_input_id(input, id, value)
}

fn contains_input_id(input: &Value, id: &str, suffix: &str) -> bool {
    match input {
        Value::String(value) => value.contains(id) || value.eq_ignore_ascii_case(suffix),
        Value::Array(values) => values.iter().any(|v| contains_input_id(v, id, suffix)),
        Value::Object(values) => values.values().any(|v| contains_input_id(v, id, suffix)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn correlation_ids_exclude_echoed_inputs_and_unstructured_values() {
        let uuid = "a0b12cc8-911e-4cf1-a3ef-a8e7bf37871f";
        let input = json!({"prompt": uuid, "images": ["d0f2928d36dc47cf9869014343233c6f"]});
        for id in [
            uuid,
            &format!("req-{}", uuid.to_ascii_uppercase()),
            "d0f2928d36dc47cf9869014343233c6f",
            "arbitrary-prompt",
            "Bearer abc",
            "https://example.invalid/?sig=abc",
            "data:image/png;base64,AAAA",
        ] {
            assert!(!safe_request_id(id, &input));
        }
        assert!(safe_request_id(uuid, &json!({})));
        assert!(safe_request_id("bfl-req-123", &input));
    }
}
