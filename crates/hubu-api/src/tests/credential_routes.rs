//! Per-agent credentials through the route layer (HUB-357). Owner actions use
//! the test fixture provider, which confirms without a real dialog.
use super::*;
use hubu_core::agent_credential::{format_credential, parse_credential, CredentialKind};

pub(super) struct Minted {
    pub(super) token: String,
    credential_id: String,
    verification_hash: String,
    secret: String,
}

fn mint(kind: CredentialKind, seed: u8) -> Minted {
    let mut entropy = [0_u8; 48];
    for (index, byte) in entropy.iter_mut().enumerate() {
        *byte = seed
            .wrapping_mul(53)
            .wrapping_add((index as u8).wrapping_mul(7));
    }
    let token = format_credential(kind, &entropy);
    let parsed = parse_credential(&token).expect("minted credential parses");
    let secret = token.rsplit('_').next().unwrap().to_string();
    Minted {
        credential_id: parsed.credential_id.clone(),
        verification_hash: parsed.verification_hash(),
        token,
        secret,
    }
}

/// Seed an active credential without adding owner-presence records to a test's history.
pub(super) fn active_token(state: &ServerState, account_id: &str) -> String {
    use hubu_core::agent_credential::NewAgentCredential;
    let account = state
        .registration
        .lock()
        .unwrap()
        .account_for_pub_id(account_id)
        .unwrap()
        .unwrap();
    let agent = mint(CredentialKind::Agent, 91);
    let now = Utc::now();
    let mut manager = state.agent_credentials.lock().unwrap();
    manager
        .record_pending(
            NewAgentCredential {
                credential_id: agent.credential_id,
                verification_hash: agent.verification_hash,
                owner_user_id: account.owner_user_id.clone(),
                agent_id: account.agent_id.clone(),
                account_id: account.id,
                harness: Some("codex".into()),
            },
            now,
        )
        .unwrap();
    manager
        .confirm(&account.owner_user_id, &[account.agent_id], now)
        .unwrap();
    agent.token
}

pub(super) fn temp_state(label: &str) -> (std::path::PathBuf, ServerState) {
    let path = std::env::temp_dir().join(format!("hubu-api-{label}-{}.sqlite", UserId::new()));
    let state = ServerState::new_with_db_path(&path).expect("server state should initialize");
    init(
        json!({ "display_name": "Alice Example", "email": "alice@example.com" }).to_string(),
        &state,
    )
    .expect("init should create an explicit user");
    (path, state)
}

pub(super) fn post(state: &ServerState, path: &str, token: &str, body: Value) -> HttpResponse {
    route(
        credential_request_with_body("POST", path, token, body),
        state,
    )
}

pub(super) fn open_session(state: &ServerState, token: &str) -> String {
    let opened = post(
        state,
        "/agents/sessions",
        token,
        json!({"client_name":"fixture", "client_version":"1"}),
    );
    assert_eq!(opened.status, 200, "{}", opened.body);
    opened.body["session_id"].as_str().unwrap().into()
}

pub(super) fn session_post(
    state: &ServerState,
    path: &str,
    token: &str,
    session: &str,
    body: Value,
) -> HttpResponse {
    let mut request = credential_request_with_body("POST", path, token, body);
    request
        .headers
        .insert("hubu-session".into(), session.into());
    route(request, state)
}

pub(super) fn get(state: &ServerState, path: &str, token: &str) -> HttpResponse {
    route(credential_request("GET", path, token), state)
}

fn record_registration_credential(state: &ServerState, seed: u8) -> Minted {
    let registration = mint(CredentialKind::Registration, seed);
    let response = post(
        state,
        "/agents/registration-credentials",
        TEST_AUTH_TOKEN,
        json!({
            "harness": "claude",
            "credential_id": registration.credential_id,
            "verification_hash": registration.verification_hash,
        }),
    );
    assert_eq!(response.status, 200, "{:?}", response.body);
    registration
}

fn register_with(
    state: &ServerState,
    bearer: &str,
    name: &str,
    credential: &Minted,
) -> HttpResponse {
    post(
        state,
        "/agents/register",
        bearer,
        json!({
            "name": name,
            "version": "v1",
            "agent_credential": {
                "credential_id": credential.credential_id,
                "verification_hash": credential.verification_hash,
            },
        }),
    )
}

pub(super) fn confirm(state: &ServerState, agent_id: &str) -> HttpResponse {
    post(
        state,
        "/agents/confirm",
        TEST_AUTH_TOKEN,
        json!({ "agent_ids": [agent_id] }),
    )
}

fn authorize(state: &ServerState, token: &str, account_id: &str) -> HttpResponse {
    post(
        state,
        "/spend/authorize",
        token,
        json!({
            "operation_key": format!("op-{}", UserId::new()),
            "account_id": account_id,
            "amount": "0.10",
            "reason": "test spend",
            "merchant": "fixture-merchant",
        }),
    )
}

fn error_code(response: &HttpResponse) -> &str {
    response.body["error_code"].as_str().unwrap_or_default()
}

/// A pending agent: registered with a registration credential, not confirmed.
pub(super) fn pending_agent(state: &ServerState, name: &str, seed: u8) -> (Minted, Value) {
    let registration = record_registration_credential(state, seed);
    let agent = mint(CredentialKind::Agent, seed.wrapping_add(1));
    let response = register_with(state, &registration.token, name, &agent);
    assert_eq!(response.status, 200, "{:?}", response.body);
    assert_eq!(response.body["credential_status"], "pending");
    (agent, response.body)
}

#[test]
fn pending_agent_is_refused_until_the_owner_confirms() {
    let (path, state) = temp_state("cred-pending");
    let (agent, registered) = pending_agent(&state, "design", 1);
    let account_id = registered["account_id"].as_str().unwrap();
    let agent_id = registered["agent_id"].as_str().unwrap();

    for response in [
        authorize(&state, &agent.token, account_id),
        get(&state, "/budgets", &agent.token),
    ] {
        assert_eq!(response.status, 403, "{:?}", response.body);
        assert_eq!(error_code(&response), "agent_pending_owner_confirmation");
        assert_eq!(response.body["retry_guidance"]["action"], "wait_for_owner");
        assert!(response.body["error"].as_str().unwrap().contains("owner"));
    }
    let agents = get(&state, "/agents", TEST_AUTH_TOKEN);
    assert_eq!(agents.body["agents"][0]["credential_status"], "pending");

    let confirmed = confirm(&state, agent_id);
    assert_eq!(confirmed.status, 200, "{:?}", confirmed.body);
    assert_eq!(confirmed.body["agents"][0]["credential_status"], "active");
    let budgets = get(&state, "/budgets", &agent.token);
    assert_eq!(budgets.status, 200, "{:?}", budgets.body);

    // Confirming again is refused: nothing is pending.
    assert_eq!(error_code(&confirm(&state, agent_id)), "agent_not_pending");
    std::fs::remove_file(path).ok();
}

#[test]
fn an_agent_spends_only_from_its_own_account() {
    let (path, state) = temp_state("cred-account");
    let (agent, registered) = pending_agent(&state, "design", 2);
    let own_account = registered["account_id"].as_str().unwrap().to_string();
    confirm(&state, registered["agent_id"].as_str().unwrap());
    let other = register_agent(
        json!({ "name": "research", "version": "v1" }).to_string(),
        &state,
    )
    .expect("legacy registration still works for the owner");

    let mismatch = authorize(&state, &agent.token, &other.account_id);
    assert_eq!(mismatch.status, 403, "{:?}", mismatch.body);
    assert_eq!(error_code(&mismatch), "agent_account_mismatch");
    let void = post(
        &state,
        "/spend/void",
        &agent.token,
        json!({
            "spend_auth_token_id": "spa_0123456789ab",
            "account_id": other.account_id,
            "operation_key": "op",
        }),
    );
    assert_eq!(error_code(&void), "agent_account_mismatch");

    let own = authorize(&state, &agent.token, &own_account);
    assert_eq!(error_code(&own), "agent_session_required");

    std::fs::remove_file(path).ok();
}

#[test]
fn a_revoked_credential_is_refused_on_the_next_request() {
    let (path, state) = temp_state("cred-revoke");
    let (agent, registered) = pending_agent(&state, "design", 3);
    let agent_id = registered["agent_id"].as_str().unwrap();
    confirm(&state, agent_id);
    assert_eq!(get(&state, "/budgets", &agent.token).status, 200);

    let revoked = post(
        &state,
        "/agents/credential/revoke",
        TEST_AUTH_TOKEN,
        json!({ "agent_id": agent_id }),
    );
    assert_eq!(revoked.status, 200, "{:?}", revoked.body);
    assert_eq!(revoked.body["credential_status"], "revoked");

    let refused = get(&state, "/budgets", &agent.token);
    assert_eq!(refused.status, 401);
    assert_eq!(error_code(&refused), "agent_credential_revoked");
    // Rotate needs an active credential, so a revoked agent comes back by
    // registering again: a pending credential on the same agent, confirmed
    // by the owner.
    let replacement = mint(CredentialKind::Agent, 33);
    let rotated = post(
        &state,
        "/agents/credential/rotate",
        TEST_AUTH_TOKEN,
        json!({
            "agent_id": agent_id,
            "credential_id": replacement.credential_id,
            "verification_hash": replacement.verification_hash,
        }),
    );
    assert_eq!(error_code(&rotated), "agent_credential_not_active");
    let registration = record_registration_credential(&state, 31);
    let again = register_with(&state, &registration.token, "design", &replacement);
    assert_eq!(again.status, 200, "{:?}", again.body);
    assert_eq!(again.body["agent_id"], agent_id);
    assert_eq!(again.body["credential_status"], "pending");
    confirm(&state, agent_id);
    assert_eq!(get(&state, "/budgets", &replacement.token).status, 200);
    std::fs::remove_file(path).ok();
}

#[test]
fn rotate_replaces_the_credential() {
    let (path, state) = temp_state("cred-rotate");
    let (old, registered) = pending_agent(&state, "design", 4);
    let agent_id = registered["agent_id"].as_str().unwrap();
    let new = mint(CredentialKind::Agent, 40);
    let early = post(
        &state,
        "/agents/credential/rotate",
        TEST_AUTH_TOKEN,
        json!({
            "agent_id": agent_id,
            "credential_id": new.credential_id,
            "verification_hash": new.verification_hash,
        }),
    );
    assert_eq!(error_code(&early), "agent_credential_not_active");
    confirm(&state, agent_id);
    let rotated = post(
        &state,
        "/agents/credential/rotate",
        TEST_AUTH_TOKEN,
        json!({
            "agent_id": agent_id,
            "credential_id": new.credential_id,
            "verification_hash": new.verification_hash,
        }),
    );
    assert_eq!(rotated.status, 200, "{:?}", rotated.body);
    assert_eq!(
        error_code(&get(&state, "/budgets", &old.token)),
        "agent_credential_revoked"
    );
    assert_eq!(get(&state, "/budgets", &new.token).status, 200);
    std::fs::remove_file(path).ok();
}

#[test]
fn re_registration_keeps_the_account_and_refuses_a_second_credential() {
    let (path, state) = temp_state("cred-rereg");
    let registration = record_registration_credential(&state, 5);
    let agent = mint(CredentialKind::Agent, 6);
    let first = register_with(&state, &registration.token, "design", &agent);
    assert_eq!(first.status, 200, "{:?}", first.body);

    // The same credential again creates nothing new.
    let again = register_with(&state, &registration.token, "design", &agent);
    assert_eq!(again.status, 200, "{:?}", again.body);
    assert_eq!(again.body["identity_resolution"], "reused");
    assert_eq!(again.body["account_id"], first.body["account_id"]);

    let intruder = mint(CredentialKind::Agent, 7);
    let refused = register_with(&state, &registration.token, "design", &intruder);
    assert_eq!(refused.status, 409, "{:?}", refused.body);
    assert_eq!(error_code(&refused), "agent_already_registered");

    // After confirmation the agent may re-register itself with its own
    // credential, and only itself.
    confirm(&state, first.body["agent_id"].as_str().unwrap());
    let own = register_with(&state, &agent.token, "design", &agent);
    assert_eq!(own.status, 200, "{:?}", own.body);
    assert_eq!(own.body["credential_status"], "active");
    let other = register_with(&state, &agent.token, "someone-else", &agent);
    assert_eq!(error_code(&other), "agent_account_mismatch");
    let agents = get(&state, "/agents", TEST_AUTH_TOKEN);
    assert_eq!(
        agents.body["agents"].as_array().unwrap().len(),
        1,
        "a refused registration creates no agent: {:?}",
        agents.body
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn owner_profile_and_registration_context_have_separate_access() {
    let (path, state) = temp_state("owner-profile");
    let owner = authenticated_user(&state).unwrap();
    let (agent, registered) = pending_agent(&state, "design", 62);
    let registration = record_registration_credential(&state, 60);
    assert_eq!(
        confirm(&state, registered["agent_id"].as_str().unwrap()).status,
        200
    );

    let profile = get(&state, "/user", TEST_AUTH_TOKEN);
    assert_eq!(profile.status, 200);
    assert_eq!(
        profile.body,
        json!({
            "user_id": owner.pub_id, "username": owner.username,
            "display_name": owner.display_name, "email": owner.email
        })
    );
    for token in [TEST_AUTH_TOKEN, &registration.token] {
        let context = get(&state, "/registration/owner", token);
        assert_eq!(context.status, 200);
        assert_eq!(
            context.body,
            json!({"user_id": owner.pub_id, "display_name": owner.display_name})
        );
    }
    for route_path in ["/user", "/registration/owner"] {
        {
            let token = &agent.token;
            let refused = get(&state, route_path, token);
            assert!(
                is_owner_authority_rejection(&refused),
                "{route_path}: {:?}",
                refused.body
            );
            let expected =
                owner_authority_required_response(&credential_request("GET", route_path, token));
            assert_eq!(refused.body, expected.body);
        }
    }

    init(json!({"display_name": "Other Owner"}).to_string(), &state).unwrap();
    let foreign = get(&state, "/registration/owner", &registration.token);
    assert_eq!(
        (foreign.status, error_code(&foreign)),
        (403, "registration_credential_scope")
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn registration_credential_reaches_only_registration() {
    let (path, state) = temp_state("cred-scope");
    let registration = record_registration_credential(&state, 8);
    for (method, sample, _) in ROUTE_SAMPLES {
        if matches!(
            (*method, *sample),
            ("POST", "/agents/register") | ("GET", "/registration/owner")
        ) {
            continue;
        }
        let response = route(
            credential_request(method, sample, &registration.token),
            &state,
        );
        assert_eq!(
            (response.status, error_code(&response)),
            if route_access(method, sample) == RouteAccess::Executor {
                (401, "executor_credential_invalid")
            } else {
                (403, "registration_credential_scope")
            },
            "{method} {sample}: {:?}",
            response.body
        );
    }
    let missing = post(
        &state,
        "/agents/register",
        &registration.token,
        json!({ "name": "design", "version": "v1" }),
    );
    assert_eq!(error_code(&missing), "agent_credential_required");
    assert_eq!(
        get(&state, "/agents", TEST_AUTH_TOKEN).body["agents"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Running `hubu init` again replaces the registration credential.
    let replacement = record_registration_credential(&state, 9);
    let agent = mint(CredentialKind::Agent, 10);
    let stale = register_with(&state, &registration.token, "design", &agent);
    assert_eq!(stale.status, 401);
    assert_eq!(error_code(&stale), "agent_credential_invalid");
    let fresh = register_with(&state, &replacement.token, "design", &agent);
    assert_eq!(fresh.status, 200, "{:?}", fresh.body);
    std::fs::remove_file(path).ok();
}

#[test]
fn unknown_and_tampered_credentials_are_invalid() {
    let (path, state) = temp_state("cred-invalid");
    let (agent, _) = pending_agent(&state, "design", 11);
    let unknown = mint(CredentialKind::Agent, 99);
    let mut tampered = agent.token.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'a' { 'b' } else { 'a' });
    for token in [unknown.token.as_str(), tampered.as_str()] {
        let response = get(&state, "/budgets", token);
        assert_eq!(response.status, 401);
        assert_eq!(error_code(&response), "agent_credential_invalid");
    }
    std::fs::remove_file(path).ok();
}

#[test]
fn confirm_names_the_agent_and_needs_the_owner() {
    let (path, state) = temp_state("cred-confirm");
    let (agent, registered) = pending_agent(&state, "design", 12);
    let agent_id = registered["agent_id"].as_str().unwrap();
    // An agent credential cannot confirm anything.
    let by_pending = post(
        &state,
        "/agents/confirm",
        &agent.token,
        json!({ "agent_ids": [agent_id] }),
    );
    assert_eq!(error_code(&by_pending), "agent_pending_owner_confirmation");

    let mut request = credential_request_with_body(
        "POST",
        "/agents/confirm",
        TEST_AUTH_TOKEN,
        json!({ "agent_ids": [agent_id] }),
    );
    request.headers.insert(
        owner_presence::NO_PROMPT_HEADER.to_string(),
        "1".to_string(),
    );
    let response = route(request, &state);
    assert_eq!(error_code(&response), OWNER_PRESENCE_REQUIRED_ERROR_CODE);
    assert_eq!(response.body["owner_action"], "agent.confirm");

    assert_eq!(confirm(&state, agent_id).status, 200);
    let records = get(
        &state,
        "/governance/owner-presence?limit=200",
        TEST_AUTH_TOKEN,
    );
    let record = records.body["records"]
        .as_array()
        .expect("presence records")
        .iter()
        .find(|record| record["action"] == "agent.confirm")
        .unwrap_or_else(|| panic!("no agent.confirm record: {:?}", records.body))
        .clone();
    assert_eq!(
        record["reason"],
        "confirm new agent \"claude/design\" on claude (reported by the agent)"
    );

    let unknown = confirm(&state, "agt_0000000000000000");
    assert_eq!(unknown.status, 404, "{:?}", unknown.body);
    assert_eq!(error_code(&unknown), "agent_not_found");
    std::fs::remove_file(path).ok();
}

#[test]
fn confirming_an_agent_from_before_v0_3_1_records_a_migration() {
    let (path, state) = temp_state("cred-migrate");
    // A v0.3.0 Codex agent, created before it had a credential.
    let legacy = post(
        &state,
        "/agents/register",
        TEST_AUTH_TOKEN,
        json!({ "name": "codex", "version": "v1" }),
    );
    assert_eq!(legacy.status, 200, "{:?}", legacy.body);
    let agent_id = legacy.body["agent_id"].as_str().unwrap().to_string();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE agent_identities SET created_at = ?1 WHERE pub_id = ?2",
            rusqlite::params![
                (chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339(),
                agent_id
            ],
        )
        .unwrap();

    // After the upgrade its MCP server registers its own credential.
    let registration = mint(CredentialKind::Registration, 40);
    let recorded = post(
        &state,
        "/agents/registration-credentials",
        TEST_AUTH_TOKEN,
        json!({
            "harness": "codex",
            "credential_id": registration.credential_id,
            "verification_hash": registration.verification_hash,
        }),
    );
    assert_eq!(recorded.status, 200, "{:?}", recorded.body);
    let own = mint(CredentialKind::Agent, 41);
    let registered = register_with(&state, &registration.token, "codex", &own);
    assert_eq!(registered.status, 200, "{:?}", registered.body);
    assert_eq!(registered.body["agent_id"], agent_id.as_str());
    assert_eq!(registered.body["credential_status"], "pending");

    // A new agent confirmed in the same dialog keeps the list mixed.
    let (_, fresh) = pending_agent(&state, "design", 42);
    let fresh_id = fresh["agent_id"].as_str().unwrap();
    let reason_for = |ids: Value| {
        let mut request = credential_request_with_body(
            "POST",
            "/agents/confirm",
            TEST_AUTH_TOKEN,
            json!({ "agent_ids": ids }),
        );
        request.headers.insert(
            owner_presence::NO_PROMPT_HEADER.to_string(),
            "1".to_string(),
        );
        route(request, &state).body["owner_action"].clone()
    };
    assert_eq!(reason_for(json!([agent_id, fresh_id])), "agent.confirm");
    assert_eq!(reason_for(json!([agent_id])), "agent.migrate_confirm");

    assert_eq!(confirm(&state, &agent_id).status, 200);
    let records = get(
        &state,
        "/governance/owner-presence?limit=200",
        TEST_AUTH_TOKEN,
    );
    let record = records.body["records"]
        .as_array()
        .expect("presence records")
        .iter()
        .find(|record| record["action"] == "agent.migrate_confirm")
        .unwrap_or_else(|| panic!("no agent.migrate_confirm record: {:?}", records.body))
        .clone();
    assert_eq!(
        record["reason"],
        "confirm existing agent \"codex\" on codex (reported by the agent)"
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn no_credential_value_reaches_storage_or_responses() {
    let (path, state) = temp_state("cred-hygiene");
    let registration = record_registration_credential(&state, 13);
    let agent = mint(CredentialKind::Agent, 14);
    let mut responses = vec![register_with(&state, &registration.token, "design", &agent)];
    let agent_id = responses[0].body["agent_id"].as_str().unwrap().to_string();
    responses.push(confirm(&state, &agent_id));
    responses.push(get(&state, "/agents", TEST_AUTH_TOKEN));
    responses.push(get(&state, "/budgets", &agent.token));
    for response in &responses {
        let body = response.body.to_string();
        for secret in [&agent.secret, &registration.secret] {
            assert!(!body.contains(secret.as_str()), "{body}");
        }
    }
    drop(state);
    let database = std::fs::read(&path).expect("database file");
    let database = String::from_utf8_lossy(&database);
    for secret in [&agent.secret, &registration.secret] {
        assert!(!database.contains(secret.as_str()));
    }
    for token in [&agent.token, &registration.token] {
        assert!(!database.contains(token.as_str()));
    }
    std::fs::remove_file(path).ok();
}

#[test]
fn registration_credential_cannot_claim_another_harness() {
    let (path, state) = temp_state("credential-harness");
    let user = authenticated_user(&state).unwrap();
    let bootstrap = record_registration_credential(&state, 30);
    let agent = mint(CredentialKind::Agent, 31);
    for target in [None, Some("codex")] {
        let envelope = registration_envelope("design", "v1", &user.pub_id, target);
        let mut body = serde_json::to_value(envelope).unwrap();
        body["agent_credential"] = json!({
            "credential_id": agent.credential_id, "verification_hash": agent.verification_hash
        });
        let result = post(&state, "/agents/register", &bootstrap.token, body);
        assert_eq!(result.status, 400, "{:?}", result.body);
    }
    assert_eq!(
        get(&state, "/agents", TEST_AUTH_TOKEN).body["agents"],
        json!([])
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn named_roles_get_distinct_accounts_and_budgets_across_harnesses() {
    let (path, state) = temp_state("role-registration");
    let owner = authenticated_user(&state).unwrap();
    let mut accounts = std::collections::HashSet::new();
    let mut budgets = std::collections::HashSet::new();
    for (i, (harness, role)) in [
        ("claude", "design"),
        ("claude", "research"),
        ("codex", "design"),
    ]
    .into_iter()
    .enumerate()
    {
        let bootstrap = mint(CredentialKind::Registration, 40 + i as u8);
        let result = post(
            &state,
            "/agents/registration-credentials",
            TEST_AUTH_TOKEN,
            json!({
                "harness":harness, "credential_id":bootstrap.credential_id, "verification_hash":bootstrap.verification_hash
            }),
        );
        assert_eq!(result.status, 200);
        let agent = mint(CredentialKind::Agent, 50 + i as u8);
        let mut envelope = registration_envelope(role, "v1", &owner.pub_id, Some(harness));
        let mut body = serde_json::to_value(&envelope).unwrap();
        body["agent_credential"] = json!({"credential_id":agent.credential_id, "verification_hash":agent.verification_hash});
        let result = post(&state, "/agents/register", &bootstrap.token, body);
        assert_eq!(result.status, 200, "{:?}", result.body);
        let id = result.body["agent_id"].as_str().unwrap();
        assert!(accounts.insert(result.body["account_id"].as_str().unwrap().to_owned()));
        assert_eq!(confirm(&state, id).status, 200);
        let budget = create_test_agent_budget(&state, id, 100 + i as i64);
        assert!(budgets.insert(budget.budget.budget_id));
        envelope.version.payload["model"] = json!({"provider":"fixture","model":"large"});
        envelope.version.fingerprint = fingerprint_payload(&envelope.version.payload);
        let upgraded = post(
            &state,
            "/agents/register",
            &agent.token,
            serde_json::to_value(envelope).unwrap(),
        );
        assert_eq!(upgraded.body["agent_id"], id);
        assert_eq!(upgraded.body["account_id"], result.body["account_id"]);
        assert_ne!(upgraded.body["version_id"], result.body["version_id"]);
        let agents = get(&state, "/agents", TEST_AUTH_TOKEN);
        assert!(agents.body["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["agent_id"] == id && a["harness"] == harness && a["role"] == role));
    }
    std::fs::remove_file(path).unwrap();
}

/// The body `hubu-unified-mcp --credential-file` sends on first start
/// (crates/hubu-unified-mcp/src/agent_credential.rs) registers a pending agent,
/// and the same role registered through the server's own envelope resolves to
/// that agent rather than a new one.
#[test]
fn mcp_first_start_registration_is_accepted_and_matches_the_role_identity() {
    use hubu_common::registration::{
        fingerprint_payload as common_fingerprint, identity_payload, REGISTRATION_PROTOCOL_VERSION,
    };
    let (path, state) = temp_state("mcp-first-start");
    let owner = authenticated_user(&state).unwrap();
    let registration = record_registration_credential(&state, 70);
    let agent = mint(CredentialKind::Agent, 71);

    let identity = identity_payload(
        REGISTRATION_PROTOCOL_VERSION,
        &owner.pub_id,
        "design",
        Some("claude"),
    );
    let identity_fingerprint = common_fingerprint(&identity);
    let version = json!({
        "protocol_version": REGISTRATION_PROTOCOL_VERSION,
        "identity_fingerprint": identity_fingerprint,
        "version_label": "0.3.0",
        "runtime": {"provider": "claude", "environment": "development"},
        "hubu_client": {"name": "hubu-unified-mcp", "version": "0.3.0"},
    });
    let body = json!({
        "protocol_version": REGISTRATION_PROTOCOL_VERSION,
        "identity": {"payload": identity, "fingerprint": identity_fingerprint},
        "version": {"payload": version, "fingerprint": common_fingerprint(&version)},
        "review": {
            "display_name": "claude/design",
            "description": "Registered by the Hubu MCP server on first start",
        },
        "agent_credential": {
            "credential_id": agent.credential_id,
            "verification_hash": agent.verification_hash,
            "harness": "claude",
        },
    });
    let registered = post(&state, "/agents/register", &registration.token, body);
    assert_eq!(registered.status, 200, "{:?}", registered.body);
    assert_eq!(registered.body["credential_status"], "pending");
    let agent_id = registered.body["agent_id"].as_str().unwrap();

    // The fingerprint helper the MCP server uses is the server's.
    assert_eq!(identity_fingerprint, fingerprint_payload(&identity));

    assert_eq!(confirm(&state, agent_id).status, 200);
    let again = post(
        &state,
        "/agents/register",
        &agent.token,
        serde_json::to_value(registration_envelope(
            "design",
            "v1",
            &owner.pub_id,
            Some("claude"),
        ))
        .unwrap(),
    );
    assert_eq!(again.status, 200, "{:?}", again.body);
    assert_eq!(again.body["agent_id"], agent_id);
    assert_eq!(again.body["account_id"], registered.body["account_id"]);
    std::fs::remove_file(path).ok();
}

#[test]
fn only_open_sessions_of_the_bound_agent_can_change_its_budget() {
    let (path, state) = temp_state("spend-session-binding");
    let (a, alice) = pending_agent(&state, "design", 12);
    let (b, bob) = pending_agent(&state, "research", 14);
    assert_eq!(
        error_code(&post(&state, "/agents/sessions", &a.token, json!({}))),
        "agent_pending_owner_confirmation"
    );
    for agent in [&alice, &bob] {
        assert!(agent.get("session_id").is_none());
        let id = agent["agent_id"].as_str().unwrap();
        assert_eq!(confirm(&state, id).status, 200);
        create_test_agent_budget(&state, id, 500);
    }
    add_policy(json!({"daily_limit":"5.00"}).to_string(), &state).unwrap();
    let first = open_session(&state, &a.token);
    let second = open_session(&state, &a.token);
    let other = open_session(&state, &b.token);
    assert!(first.starts_with("ags_") && first != second);
    let spend = json!({"operation_key":"fixture-a", "amount":"0.10", "reason":"fixture", "merchant":"fixture-shop"});
    for endpoint in ["/spend", "/spend/authorize", "/spend/void"] {
        let mut foreign = spend.clone();
        foreign["account_id"] = bob["account_id"].clone();
        assert_eq!(
            error_code(&session_post(&state, endpoint, &a.token, &first, foreign)),
            "agent_account_mismatch"
        );
        for invalid in [other.as_str(), "ags_unknown"] {
            assert_eq!(
                error_code(&session_post(
                    &state,
                    endpoint,
                    &a.token,
                    invalid,
                    spend.clone()
                )),
                "agent_session_invalid"
            );
        }
        assert_eq!(
            error_code(&post(&state, endpoint, &a.token, spend.clone())),
            "agent_session_required"
        );
    }
    let watch = |token: &str| get(&state, "/watch", token).body["rows"][0].clone();
    let untouched = |row: &Value| {
        assert_eq!(test_amount_units(&row["consumed"]), 0);
        assert_eq!(test_amount_units(&row["frozen"]), 0);
        assert_eq!(test_amount_units(&row["available"]), 5_000_000);
    };
    untouched(&watch(&a.token));
    for (i, session) in [&first, &second].into_iter().enumerate() {
        let mut body = spend.clone();
        body["operation_key"] = json!(format!("fixture-payment-{i}"));
        let paid = session_post(&state, "/spend", &a.token, session, body);
        assert_eq!(paid.status, 200, "{}", paid.body);
        assert_eq!(paid.body["account_id"], alice["account_id"]);
        assert_eq!(paid.body["payment"]["status"], "succeeded");
    }
    assert_eq!(test_amount_units(&watch(&a.token)["consumed"]), 200_000);
    let auth = session_post(&state, "/spend/authorize", &a.token, &second, spend.clone());
    assert_eq!(auth.status, 200, "{}", auth.body);
    let void = json!({"operation_key": spend["operation_key"], "spend_auth_token_id": auth.body["auth_token_id"]});
    let foreign = session_post(&state, "/spend/void", &b.token, &other, void.clone());
    let missing = session_post(
        &state,
        "/spend/void",
        &b.token,
        &other,
        json!({"operation_key": spend["operation_key"], "spend_auth_token_id": SpendAuthTokenId::new()}),
    );
    assert_eq!(foreign.status, 404);
    assert_eq!(
        (foreign.status, foreign.body),
        (missing.status, missing.body)
    );
    assert_eq!(test_amount_units(&watch(&a.token)["frozen"]), 100_000);
    assert_eq!(
        session_post(&state, "/spend/void", &a.token, &first, void).status,
        200
    );
    assert_eq!(test_amount_units(&watch(&a.token)["frozen"]), 0);
    untouched(&watch(&b.token));
    assert_eq!(
        error_code(&session_post(
            &state,
            "/agents/sessions/end",
            &b.token,
            &second,
            json!({})
        )),
        "agent_session_invalid"
    );
    assert_eq!(
        session_post(&state, "/agents/sessions/end", &a.token, &second, json!({})).status,
        200
    );
    assert_eq!(
        error_code(&session_post(&state, "/spend", &a.token, &second, spend)),
        "agent_session_invalid"
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn wallet_replay_from_a_new_session_keeps_the_authorizing_session_after_restart() {
    let (path, state) = temp_state("wallet-session-replay");
    let (credential, registered) = pending_agent(&state, "wallet-session", 57);
    let agent = registered["agent_id"].as_str().unwrap();
    assert_eq!(confirm(&state, agent).status, 200);
    add_policy(json!({"daily_limit":"5.00"}).to_string(), &state).unwrap();
    create_test_agent_budget(&state, agent, 1000);
    let origin = open_session(&state, &credential.token);
    let second = open_session(&state, &credential.token);
    let body = json!({"operation_key":"wallet-replay","amount":"1.00","merchant":"Acme Cafe","reason":"mock rail"});
    let authorized = session_post(
        &state,
        "/spend/authorize",
        &credential.token,
        &origin,
        body.clone(),
    );
    assert_eq!(authorized.status, 200, "{}", authorized.body);
    drop(state);
    let state = ServerState::new_with_db_path(&path).unwrap();
    let paid = session_post(&state, "/spend", &credential.token, &second, body);
    assert_eq!(paid.status, 200, "{}", paid.body);
    assert_eq!(paid.body["decision_id"], authorized.body["decision_id"]);
    assert_eq!(paid.body["payment"]["status"], "succeeded");
    let ledger = get(&state, "/ledger/transactions", &credential.token);
    assert_eq!(ledger.status, 200, "{}", ledger.body);
    let rows = ledger.body["transactions"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["session_id"], origin);
    let entries = rows[0]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| e["session_id"] == origin));
    std::fs::remove_file(path).unwrap();
}
