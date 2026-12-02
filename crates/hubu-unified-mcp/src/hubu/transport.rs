use std::time::Duration;

use crate::{BackendClient, BackendOwner};
use serde_json::{json, Value};

use super::response::{redact_backend_value, ForwardError};
use super::routing::HubuHttpRequestV1;

/// Shared by the stdio thread and the durable operation worker for this MCP process.
#[derive(Default)]
pub(crate) struct AgentConnection {
    handshake: Option<Value>,
    session: Option<Session>,
}

#[derive(serde::Deserialize)]
struct Session {
    session_id: String,
    account_id: String,
}

impl BackendClient {
    pub(crate) fn initialize_session(&self, params: &Value) {
        let Some(connection) = &self.agent_connection else {
            return;
        };
        let mut connection = connection.lock().expect("agent connection lock poisoned");
        if let Some(previous) = connection.session.take() {
            self.close_session(&previous);
        }
        let handshake = json!({
            "client_name": params["clientInfo"]["name"].as_str(),
            "client_version": params["clientInfo"]["version"].as_str(),
            "conversation_id": params["_meta"]["conversation_id"].as_str(),
            "thread_id": params["_meta"]["thread_id"].as_str(),
        });
        // A pending confirmation or an offline Hubu must not disable the MCP
        // shell or Gongbu. A later spend may open the session after recovery.
        connection.session = self.open_session(&handshake).ok();
        connection.handshake = Some(handshake);
    }

    fn open_session(&self, handshake: &Value) -> anyhow::Result<Session> {
        let response = self.send_hubu(
            &HubuHttpRequestV1 {
                method: "POST",
                path: "/agents/sessions".into(),
                body: Some(handshake.clone()),
            },
            None,
        )?;
        serde_json::from_value(response).map_err(|_| ForwardError::InvalidResponse.into())
    }

    fn close_session(&self, session: &Session) {
        // Graceful shutdown is best effort. Idle expiry covers a lost connection.
        let _ = self.send_hubu(
            &HubuHttpRequestV1 {
                method: "POST",
                path: "/agents/sessions/end".into(),
                body: Some(json!({})),
            },
            Some(&session.session_id),
        );
    }

    pub(crate) fn end_session(&self) {
        if let Some(connection) = &self.agent_connection {
            let mut connection = connection.lock().expect("agent connection lock poisoned");
            connection.handshake = None;
            if let Some(session) = connection.session.take() {
                self.close_session(&session);
            }
        }
    }

    pub(super) fn execute_hubu(&self, mut request: HubuHttpRequestV1) -> anyhow::Result<Value> {
        debug_assert_eq!(self.owner, BackendOwner::Hubu);
        if !is_approved_http_route(request.method, &request.path) {
            return Err(ForwardError::InvalidRoute.into());
        }
        let Some(connection) = self.agent_connection.as_ref().filter(|_| {
            request.method == "POST"
                && matches!(
                    request.path.as_str(),
                    "/spend" | "/spend/authorize" | "/spend/void"
                )
        }) else {
            return self.send_hubu(&request, None);
        };
        let mut connection = connection.lock().expect("agent connection lock poisoned");
        let AgentConnection { handshake, session } = &mut *connection;
        let handshake = handshake
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("agent spend requires MCP initialize"))?;
        let active = match session {
            Some(active) => active,
            None => session.insert(self.open_session(handshake)?),
        };
        if let Some(account) = request
            .body
            .as_mut()
            .and_then(Value::as_object_mut)
            .and_then(|body| body.remove("account_id"))
        {
            if account.as_str() != Some(&active.account_id) {
                anyhow::bail!(
                    "agent_account_mismatch: this credential belongs to a different account"
                );
            }
        }
        let result = self.send_hubu(&request, Some(&active.session_id));
        if let Err(error) = &result {
            if matches!(error.downcast_ref::<ForwardError>(),
                Some(ForwardError::Application { error_code: Some(code), .. }) if code == "agent_session_invalid")
            {
                *session = None;
                let fresh = session.insert(self.open_session(handshake)?);
                return self.send_hubu(&request, Some(&fresh.session_id));
            }
        }
        result
    }

    fn send_hubu(
        &self,
        request: &HubuHttpRequestV1,
        session_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        let is_read = request.method == "GET";
        let url = self
            .endpoint
            .join(request.path.trim_start_matches('/'))
            .map_err(|_| ForwardError::InvalidRoute)?;
        let mut builder = match request.method {
            "GET" => self.http.get(url),
            "POST" => self.http.post(url),
            _ => return Err(ForwardError::InvalidRoute.into()),
        };
        if request.path == "/spend/approval/prompt" {
            // The server holds the request for the 60-second owner dialog.
            builder = builder.timeout(Duration::from_secs(65));
        }
        if let Some(id) = session_id {
            builder = builder.header("Hubu-Session", id);
        }
        if let Some(body) = &request.body {
            builder = builder.json(body);
        }
        let response = builder.send().map_err(|error| {
            if error.is_connect() || is_read {
                ForwardError::Unavailable
            } else {
                ForwardError::AmbiguousTransport
            }
        })?;
        let status = response.status();
        let body = response.json::<Value>().map_err(|error| {
            if is_read && (error.is_timeout() || error.is_body()) {
                ForwardError::Unavailable
            } else if is_read {
                ForwardError::InvalidResponse
            } else {
                ForwardError::AmbiguousTransport
            }
        })?;
        if !status.is_success() {
            let body = redact_backend_value(body, &self.bearer_token);
            let message = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
                .to_string();
            return Err(ForwardError::Application {
                status: status.as_u16(),
                message,
                error_code: body
                    .get("error_code")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                approval_status: body
                    .get("approval_status")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                retry_guidance: body.get("retry_guidance").cloned(),
            }
            .into());
        }
        Ok(body)
    }
}

pub(super) fn is_approved_http_route(method: &str, path: &str) -> bool {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    matches!(
        (method, path),
        ("GET", "/health")
            | ("GET", "/registration/guidance")
            | ("POST", "/agents/register")
            | ("GET", "/policies/show")
            | ("POST", "/spend")
            | ("POST", "/spend/authorize")
            | ("POST", "/spend/void")
            | ("GET", "/spend/approval")
            | ("POST", "/spend/approval/prompt")
            | ("GET", "/agents")
            | ("GET", "/budgets")
            | ("GET", "/ledger")
            | ("GET", "/ledger/transactions")
            | ("GET", "/spend/authorizations")
            | ("GET", "/spend/authorizations/show")
    )
}
