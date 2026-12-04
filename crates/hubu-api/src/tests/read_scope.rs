//! Scoped reads for an agent's own credential (HUB-360, v0.3.1 spec section
//! 8). Two confirmed agents each have a budget, a wallet payment and a pending
//! approval; the agent reads only its own, and the owner and the shared v0.3.0
//! agent credential keep the whole view.
use super::credential_routes::{
    confirm, get, open_session, pending_agent, post, session_post, temp_state,
};
use super::*;

/// Agent read routes that return no account data.
const UNSCOPED_AGENT_READS: &[&str] = &["/owner/presence"];

struct Scoped {
    token: String,
    agent_id: String,
    account_id: String,
    budget_id: String,
    authorization_id: String,
    approval_request_id: String,
    transaction_id: String,
}

impl Scoped {
    /// Every id of this agent's account a read could disclose.
    fn ids(&self) -> [&str; 6] {
        [
            &self.agent_id,
            &self.account_id,
            &self.budget_id,
            &self.authorization_id,
            &self.approval_request_id,
            &self.transaction_id,
        ]
    }
}

struct Fixture {
    path: std::path::PathBuf,
    state: ServerState,
    a: Scoped,
    b: Scoped,
    default_policy_id: String,
    b_policy_id: String,
}

fn ok(state: &ServerState, path: &str, token: &str) -> Value {
    let response = get(state, path, token);
    assert_eq!(response.status, 200, "GET {path}: {}", response.body);
    response.body
}

/// A confirmed agent with its own credential, a budget, one wallet payment
/// and one pending approval.
fn scoped_agent(state: &ServerState, name: &str, seed: u8) -> Scoped {
    let (minted, registered) = pending_agent(state, name, seed);
    let agent_id = registered["agent_id"].as_str().unwrap().to_string();
    let account_id = registered["account_id"].as_str().unwrap().to_string();
    assert_eq!(confirm(state, &agent_id).status, 200);
    let budget = create_test_agent_budget(state, &agent_id, 1_000);
    let session = open_session(state, &minted.token);
    let spend = |path: &str, amount: &str| {
        let response = session_post(
            state,
            path,
            &minted.token,
            &session,
            json!({
                "operation_key": format!("{name}-{amount}"),
                "account_id": account_id,
                "amount": amount,
                "reason": "scoped read fixture",
                "merchant": "Acme Cafe",
            }),
        );
        assert_eq!(response.status, 200, "{path}: {}", response.body);
        response.body
    };
    let paid = spend("/spend", "1.00");
    assert_eq!(paid["payment"]["status"], "succeeded", "{paid}");
    let pending = spend("/spend/authorize", "6.00");
    assert_eq!(pending["decision"], "needs_approval", "{pending}");
    let transactions = ok(
        state,
        &format!("/ledger/transactions?agent_id={agent_id}"),
        TEST_AUTH_TOKEN,
    );
    Scoped {
        token: minted.token,
        transaction_id: transactions["transactions"][0]["id"]
            .as_str()
            .unwrap()
            .to_string(),
        budget_id: budget.budget.budget_id,
        authorization_id: paid["decision_id"].as_str().unwrap().to_string(),
        approval_request_id: pending["approval"]["approval_request_id"]
            .as_str()
            .unwrap()
            .to_string(),
        agent_id,
        account_id,
    }
}

/// Agent A runs on the user default policy; agent B has its own override.
fn fixture(label: &str) -> Fixture {
    let (path, state) = temp_state(label);
    let default = add_policy(json!({ "daily_limit": "5.00" }).to_string(), &state)
        .expect("default policy applies");
    let a = scoped_agent(&state, "design", 31);
    let b = scoped_agent(&state, "research", 33);
    let b_policy = add_policy(
        json!({ "agent_id": b.agent_id, "daily_limit": "5.00" }).to_string(),
        &state,
    )
    .expect("override policy applies");
    assert_ne!(default.policy_id, b_policy.policy_id);
    Fixture {
        path,
        state,
        a,
        b,
        default_policy_id: default.policy_id,
        b_policy_id: b_policy.policy_id,
    }
}

/// A well-formed public id that names nothing: the same prefix and length.
fn missing_like(id: &str) -> String {
    let (prefix, suffix) = id.rsplit_once('_').expect("public ids carry a prefix");
    format!("{prefix}_{}", "0".repeat(suffix.len()))
}

/// Every agent-class read, with A's credential, and the A id it must show.
fn reads(f: &Fixture) -> Vec<(String, String)> {
    let a = &f.a;
    vec![
        ("/budgets".into(), a.budget_id.clone()),
        ("/budgets?all=true".into(), a.budget_id.clone()),
        ("/ledger".into(), a.transaction_id.clone()),
        ("/ledger/transactions".into(), a.transaction_id.clone()),
        ("/ledger/summary".into(), a.agent_id.clone()),
        ("/spend/authorizations".into(), a.authorization_id.clone()),
        (
            format!(
                "/spend/authorizations/show?authorization_id={}",
                a.authorization_id
            ),
            a.authorization_id.clone(),
        ),
        (
            format!(
                "/spend/approval?approval_request_id={}",
                a.approval_request_id
            ),
            a.approval_request_id.clone(),
        ),
        ("/watch".into(), a.agent_id.clone()),
        ("/agents".into(), a.agent_id.clone()),
        ("/agents?all=true".into(), a.agent_id.clone()),
        ("/policies".into(), f.default_policy_id.clone()),
        ("/policies/show".into(), f.default_policy_id.clone()),
    ]
}

#[test]
fn an_agent_reads_only_its_own_account() {
    let f = fixture("read-scope-sweep");
    let reads = reads(&f);
    // A new agent read route must join this sweep or say why it is unscoped.
    for (method, path, access) in ROUTE_ACCESS {
        if *method == "GET" && *access == RouteAccess::Agent {
            assert!(
                UNSCOPED_AGENT_READS.contains(path)
                    || reads
                        .iter()
                        .any(|(read, _)| read.split('?').next() == Some(*path)),
                "GET {path} is an agent read missing from the scoped-read sweep"
            );
        }
    }
    let b_ids: Vec<&str> =
        f.b.ids()
            .into_iter()
            .chain([f.b_policy_id.as_str()])
            .collect();
    for (path, own) in &reads {
        let body = ok(&f.state, path, &f.a.token).to_string();
        assert!(
            body.contains(own.as_str()),
            "GET {path} lost A's {own}: {body}"
        );
        for foreign in &b_ids {
            assert!(
                !body.contains(foreign),
                "GET {path} leaked B's {foreign}: {body}"
            );
        }
    }
    // Counts and pagination boundaries must be derived from the same account.
    for agent in [&f.a, &f.b] {
        let summary = ok(&f.state, "/ledger/summary", &agent.token);
        assert_eq!(summary["totals"][0]["chain_count"], 1);
        let ledger = ok(&f.state, "/ledger/transactions?limit=1", &agent.token);
        assert!(ledger["next_cursor"].is_null());
    }
    let page = ok(&f.state, "/ledger/transactions?limit=1", TEST_AUTH_TOKEN);
    let cursor = page["next_cursor"]
        .as_str()
        .expect("owner has two postings");
    let continuation = format!("/ledger/transactions?limit=1&cursor={cursor}");
    assert_eq!(
        ok(&f.state, &continuation, TEST_AUTH_TOKEN)["transactions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        get(&f.state, &continuation, &f.a.token).body["error"],
        "history cursor does not match query"
    );

    // The owner and the shared v0.3.0 agent credential keep the whole view.
    for token in [TEST_AUTH_TOKEN, TEST_AGENT_TOKEN] {
        for (path, own, other) in [
            ("/budgets", &f.a.budget_id, &f.b.budget_id),
            ("/ledger", &f.a.transaction_id, &f.b.transaction_id),
            (
                "/ledger/transactions",
                &f.a.transaction_id,
                &f.b.transaction_id,
            ),
            ("/ledger/summary", &f.a.agent_id, &f.b.agent_id),
            (
                "/spend/authorizations",
                &f.a.authorization_id,
                &f.b.authorization_id,
            ),
            ("/watch", &f.a.agent_id, &f.b.agent_id),
            ("/agents", &f.a.agent_id, &f.b.agent_id),
            ("/agents?all=true", &f.a.agent_id, &f.b.agent_id),
            ("/policies", &f.default_policy_id, &f.b_policy_id),
        ] {
            let body = ok(&f.state, path, token).to_string();
            assert!(
                body.contains(own.as_str()) && body.contains(other.as_str()),
                "GET {path} must show both agents to {token}: {body}"
            );
        }
    }
    std::fs::remove_file(&f.path).ok();
}

#[test]
fn a_foreign_id_answers_like_a_missing_one() {
    let f = fixture("read-scope-foreign");
    let (a, b) = (&f.a, &f.b);
    let missing_decision = SpendDecisionId::new().to_string();
    // (request template with `{id}`, B's id, a well-formed id that names nothing)
    let cases: Vec<(String, &str, String)> = vec![
        (
            "GET /spend/authorizations/show?authorization_id={id}".into(),
            &b.authorization_id,
            missing_decision.clone(),
        ),
        (
            "GET /spend/authorizations/show?agent_id={id}&operation_key=research-1.00".into(),
            &b.agent_id,
            missing_like(&b.agent_id),
        ),
        (
            "GET /spend/authorizations?agent_id={id}".into(),
            &b.agent_id,
            missing_like(&b.agent_id),
        ),
        (
            "GET /spend/authorizations?account_id={id}".into(),
            &b.account_id,
            missing_like(&b.account_id),
        ),
        (
            "GET /spend/approval?approval_request_id={id}".into(),
            &b.approval_request_id,
            missing_decision.clone(),
        ),
        (
            "GET /policies/show?policy_id={id}".into(),
            &f.b_policy_id,
            missing_like(&f.b_policy_id),
        ),
        (
            "GET /policies/show?agent_id={id}".into(),
            &b.agent_id,
            missing_like(&b.agent_id),
        ),
        (
            "GET /ledger/transactions?agent_id={id}".into(),
            &b.agent_id,
            missing_like(&b.agent_id),
        ),
        (
            "GET /ledger/transactions?account_id={id}".into(),
            &b.account_id,
            missing_like(&b.account_id),
        ),
        (
            format!(
                "GET /ledger/transactions?agent_id={}&budget_id={{id}}",
                a.agent_id
            ),
            &b.budget_id,
            missing_like(&b.budget_id),
        ),
        (
            "GET /ledger/summary?agent_id={id}".into(),
            &b.agent_id,
            missing_like(&b.agent_id),
        ),
        (
            "GET /ledger/summary?account_id={id}".into(),
            &b.account_id,
            missing_like(&b.account_id),
        ),
        (
            r#"POST /spend/approval/prompt {"approval_request_id":"{id}"}"#.into(),
            &b.approval_request_id,
            missing_decision.clone(),
        ),
    ];
    let send = |template: &str, id: &str, token: &str| {
        let request = template.replace("{id}", id);
        let (method, rest) = request.split_once(' ').unwrap();
        let response = match rest.split_once(' ') {
            Some((path, body)) => post(&f.state, path, token, serde_json::from_str(body).unwrap()),
            None => get(&f.state, rest, token),
        };
        assert_eq!(method == "POST", rest.contains(' '));
        // The body may echo the requested id; compare it with the id masked.
        (
            response.status,
            response.body.to_string().replace(id, "<id>"),
        )
    };
    for (template, foreign, missing) in &cases {
        let as_foreign = send(template, foreign, &f.a.token);
        let as_missing = send(template, missing, &f.a.token);
        assert!(
            as_foreign.0 >= 400,
            "{template} with B's id: {as_foreign:?}"
        );
        if template.starts_with("GET /spend/authorizations/show?") {
            assert_eq!(as_foreign.0, 404);
        }
        assert_eq!(as_foreign, as_missing, "{template}");
    }
    // B's ids are real: the owner reads them.
    for path in [
        format!(
            "/spend/authorizations/show?authorization_id={}",
            b.authorization_id
        ),
        format!(
            "/spend/approval?approval_request_id={}",
            b.approval_request_id
        ),
        format!("/policies/show?policy_id={}", f.b_policy_id),
        format!(
            "/ledger/transactions?agent_id={}&budget_id={}",
            b.agent_id, b.budget_id
        ),
    ] {
        ok(&f.state, &path, TEST_AUTH_TOKEN);
    }
    // B's approval is still pending: A's prompt raised nothing.
    let approval = ok(
        &f.state,
        &format!(
            "/spend/approval?approval_request_id={}",
            b.approval_request_id
        ),
        &b.token,
    );
    assert_eq!(approval["status"], "pending", "{approval}");
    std::fs::remove_file(&f.path).ok();
}

#[test]
fn an_agent_sees_only_the_policy_that_applies_to_it() {
    let f = fixture("read-scope-policy");
    let only = |token: &str| {
        let body = ok(&f.state, "/policies", token);
        let policies = body["policies"].as_array().unwrap().clone();
        assert_eq!(policies.len(), 1, "{body}");
        policies[0].clone()
    };
    let a_policy = only(&f.a.token);
    assert_eq!(
        (
            &a_policy["scope"],
            &a_policy["agent_id"],
            &a_policy["policy_id"]
        ),
        (
            &json!("user_default"),
            &Value::Null,
            &json!(f.default_policy_id)
        )
    );
    let b_policy = only(&f.b.token);
    assert_eq!(
        (
            &b_policy["scope"],
            &b_policy["agent_id"],
            &b_policy["policy_id"]
        ),
        (
            &json!("agent_override"),
            &json!(f.b.agent_id),
            &json!(f.b_policy_id)
        )
    );

    for path in [
        "/policies/show".to_string(),
        format!("/policies/show?agent_id={}", f.a.agent_id),
    ] {
        let shown = ok(&f.state, &path, &f.a.token);
        assert_eq!(shown["policy_id"], f.default_policy_id, "{path}: {shown}");
        assert_eq!(
            shown["assignments"],
            json!([{
                "scope": "user_default",
                "agent_id": null,
                "attached_at": shown["assignments"][0]["attached_at"],
                "updated_at": shown["assignments"][0]["updated_at"],
            }]),
            "{path}"
        );
        assert!(!shown.to_string().contains(&f.b.agent_id));
    }
    let shown = ok(&f.state, "/policies/show", &f.b.token);
    assert_eq!(shown["policy_id"], f.b_policy_id, "{shown}");
    let assignments = shown["assignments"].as_array().unwrap();
    assert_eq!(assignments.len(), 1, "{shown}");
    assert_eq!(assignments[0]["agent_id"], f.b.agent_id);

    // The owner still lists the default and the override.
    let owner = ok(&f.state, "/policies", TEST_AUTH_TOKEN);
    assert_eq!(owner["policies"].as_array().unwrap().len(), 2, "{owner}");
    std::fs::remove_file(&f.path).ok();
}
