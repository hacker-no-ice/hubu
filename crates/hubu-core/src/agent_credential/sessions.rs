//! Authenticated MCP connections. Historical registration sessions never convey authority.
use super::*;
use crate::telemetry::log_event;
use hubu_common::ids::AgentSessionId;
use serde_json::json;

/// Self-reported MCP metadata, never consulted when validating spend.
#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionMetadata {
    pub client_name: Option<String>,
    pub client_version: Option<String>,
    pub conversation_id: Option<String>,
    pub thread_id: Option<String>,
}

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS agent_credential_sessions (
        session_id TEXT PRIMARY KEY,
        account_id TEXT NOT NULL,
        credential_id TEXT NOT NULL REFERENCES agent_credentials(credential_id),
        harness TEXT,
        client_name TEXT,
        client_version TEXT,
        conversation_id TEXT,
        thread_id TEXT,
        started_at INTEGER NOT NULL,
        last_seen_at INTEGER NOT NULL,
        ended_at INTEGER
    );
    CREATE INDEX IF NOT EXISTS agent_credential_sessions_open
        ON agent_credential_sessions(credential_id, last_seen_at) WHERE ended_at IS NULL;
";

impl AgentCredentialManager {
    pub fn open_session(
        &mut self,
        credential_id: &str,
        metadata: &SessionMetadata,
        now: DateTime<Utc>,
    ) -> Result<String, AgentCredentialError> {
        let tx = self.conn.transaction()?;
        let expired = expire_idle(&tx, credential_id, now)?;
        let id = format!("ags_{}", AgentSessionId::new().public_suffix());
        let inserted = tx.execute(
            "INSERT INTO agent_credential_sessions
             (session_id, account_id, credential_id, harness, client_name, client_version, conversation_id, thread_id, started_at, last_seen_at)
             SELECT ?1, account_id, credential_id, harness, ?3, ?4, ?5, ?6, ?7, ?7 FROM agent_credentials
             WHERE credential_id = ?2 AND status = 'active'",
            params![id, credential_id, metadata.client_name, metadata.client_version, metadata.conversation_id, metadata.thread_id, now.timestamp_millis()],
        )?;
        if inserted == 0 {
            return Err(AgentCredentialError::NotActive);
        }
        tx.commit()?;
        log_ended(credential_id, expired, "idle");
        log_event(
            "info",
            "agent_session_started",
            json!({"credential_id": credential_id, "session_id": id}),
        );
        Ok(id)
    }

    pub fn touch_session(
        &mut self,
        credential_id: &str,
        session_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, AgentCredentialError> {
        let tx = self.conn.transaction()?;
        let expired = expire_idle(&tx, credential_id, now)?;
        let updated = tx.execute(
            "UPDATE agent_credential_sessions SET last_seen_at = MAX(last_seen_at, ?3)
             WHERE credential_id = ?1 AND session_id = ?2 AND ended_at IS NULL",
            params![credential_id, session_id, now.timestamp_millis()],
        )?;
        tx.commit()?;
        log_ended(credential_id, expired, "idle");
        Ok(updated == 1)
    }

    pub fn end_session(
        &mut self,
        credential_id: &str,
        session_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, AgentCredentialError> {
        let changed = self.conn.execute(
            "UPDATE agent_credential_sessions SET ended_at = ?3
             WHERE credential_id = ?1 AND session_id = ?2 AND ended_at IS NULL",
            params![credential_id, session_id, now.timestamp_millis()],
        )?;
        if changed == 1 {
            log_ended(credential_id, vec![session_id.to_owned()], "disconnect");
        }
        Ok(changed == 1)
    }
}

const IDLE_MS: i64 = 24 * 60 * 60 * 1000;

fn expire_idle(
    conn: &Connection,
    credential: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<Vec<String>> {
    conn.prepare(
        "UPDATE agent_credential_sessions SET ended_at = last_seen_at + ?3
        WHERE credential_id = ?1 AND ended_at IS NULL AND last_seen_at <= ?2 RETURNING session_id",
    )?
    .query_map(
        params![credential, now.timestamp_millis() - IDLE_MS, IDLE_MS],
        |row| row.get(0),
    )?
    .collect()
}

pub(super) fn log_ended(credential_id: &str, sessions: Vec<String>, reason: &str) {
    for session in sessions {
        log_event(
            "info",
            "agent_session_ended",
            json!({"credential_id": credential_id, "session_id": session, "reason": reason}),
        );
    }
}
