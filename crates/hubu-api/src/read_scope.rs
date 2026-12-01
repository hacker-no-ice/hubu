//! Whose data a read returns (HUB-360, v0.3.1 spec section 8).
//!
//! Authentication resolves the scope once and the read services take it as a
//! required argument, so a new read route is scoped by default. Anything
//! outside the scope answers exactly like an id that does not exist.
use super::*;
use hubu_common::ids::AgentAccountId;

/// Whose data a read may return.
#[derive(Clone, Debug)]
pub(super) enum ReadScope {
    /// The owner, and the shared v0.3.0 agent credential (owner decision).
    Owner,
    /// One agent's own credential: only its account's records.
    Account {
        owner_user_id: UserId,
        agent_id: AgentId,
        account_id: AgentAccountId,
    },
}

impl ReadScope {
    pub(super) fn for_principal(principal: &agent_credentials::Principal) -> Self {
        match &principal.agent {
            Some(own) => Self::Account {
                owner_user_id: own.owner_user_id.clone(),
                agent_id: own.agent_id.clone(),
                account_id: own.account_id.clone(),
            },
            None => Self::Owner,
        }
    }

    /// The user reads run as: the selected owner, or the credential's owner.
    pub(super) fn user_context(&self, state: &ServerState) -> Result<UserContext> {
        match self {
            Self::Owner => authenticated_user_context(state),
            Self::Account { owner_user_id, .. } => Ok(UserContext::new(owner_user_id.clone())),
        }
    }

    pub(super) fn admits_agent(&self, agent: &AgentId) -> bool {
        match self {
            Self::Owner => true,
            Self::Account { agent_id, .. } => agent_id == agent,
        }
    }

    pub(super) fn admits_account(&self, account: &AgentAccountId) -> bool {
        match self {
            Self::Owner => true,
            Self::Account { account_id, .. } => account_id == account,
        }
    }

    /// Resolves a public agent id. An agent outside the scope is unknown.
    pub(super) fn resolve_agent(
        &self,
        agent_pub_id: &str,
        user: &UserContext,
        state: &ServerState,
    ) -> Result<AgentId> {
        match self {
            Self::Owner => resolve_agent_id_for_user(agent_pub_id, user, state),
            Self::Account { agent_id, .. } => state
                .registration
                .lock()
                .map_err(|_| anyhow!("registration manager lock poisoned"))?
                .agent_id_for_pub_id(agent_pub_id)?
                .filter(|found| found == agent_id)
                .ok_or_else(|| unknown_public_agent(agent_pub_id)),
        }
    }
}
