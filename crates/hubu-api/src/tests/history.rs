use super::*;

fn read(state: &ServerState, path: &str) -> Value {
    let response = route(authenticated_get_request(path), state);
    assert_eq!(response.status, 200, "{}", response.body);
    response.body
}
fn settle(
    state: &ServerState,
    agent: &RegisterAgentHttpResponse,
    auth: &SpendHttpResponse,
    amount: i64,
) -> Value {
    settle_precise(state, agent, auth, amount, 3)
}
fn settle_precise(
    state: &ServerState,
    agent: &RegisterAgentHttpResponse,
    auth: &SpendHttpResponse,
    amount: i64,
    scale: u32,
) -> Value {
    let claim = claim_executor_spend(json!({"spend_auth_token_id":auth.auth_token_id,"account_id":agent.account_id,"amount":auth.budget_hold.as_ref().unwrap().amount,"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),"merchant":"gongbu.image"}).to_string(),state).unwrap();
    let mut receipt = precise_settlement_receipt_json(amount, scale);
    receipt["artifact_reference"] =
        json!("https://vendor.example/artifact?token=VERY_PRIVATE_ARTIFACT");
    receipt["provider_request_id"] = json!("Bearer VERY_PRIVATE_PROVIDER");
    receipt["price_model_snapshot"]["credential"] = json!("VERY_PRIVATE_CREDENTIAL");
    finalize_executor_spend(
        json!({"claim_id":claim.claim_id,"receipt":receipt}).to_string(),
        state,
        true,
    )
    .unwrap()
}

#[test]
fn provider_history_is_canonical_precise_private_and_budget_scoped() {
    let (path, state, agent, auth) = setup_executor_authorization("history-precise");
    let budget = auth.budget_hold.as_ref().unwrap().budget_id.clone();
    let url = format!(
        "/ledger/transactions?agent_id={}&budget_id={budget}&limit=1",
        agent.agent_id
    );
    let empty = read(&state, &url);
    assert_eq!(empty["transactions"], json!([]));
    assert_eq!(test_amount_units(&empty["coverage"]["consumed_amount"]), 0);
    assert_eq!(empty["coverage"]["pending_hold_count"], 1);
    let settled = settle(&state, &agent, &auth, 1);
    let first = read(&state, &url);
    assert_eq!(first["transactions"].as_array().unwrap().len(), 1);
    let posting = &first["transactions"][0];
    assert_eq!(posting["kind"], "external_provider");
    assert_eq!(posting["effective_cost"]["amount"], "1");
    assert_eq!(posting["effective_cost"]["scale"], 3);
    assert_eq!(test_amount_units(&posting["budget_charge_delta"]), 1000);
    assert_eq!(posting["authorization_id"], auth.decision_id);
    assert_eq!(posting["settlement_id"], settled["settlement_id"]);
    assert_eq!(
        test_amount_units(&first["coverage"]["recorded_budget_charges"]),
        1000
    );
    assert_eq!(
        test_amount_units(&first["coverage"]["unaccounted_consumption"]),
        0
    );
    assert_eq!(read(&state, "/ledger")["transactions"], json!([]));
    let authorization_records = read(
        &state,
        &format!(
            "/spend/authorizations?agent_id={}&status=settled",
            agent.agent_id
        ),
    );
    assert_eq!(
        authorization_records["authorization_records"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let flow = &authorization_records["authorization_records"][0];
    assert_eq!(flow["authorization_id"], auth.decision_id);
    assert!(flow.get("workflow_id").is_none());
    assert!(authorization_records.get("workflows").is_none());
    assert_eq!(flow["ledger_transaction_ids"][0], posting["id"]);
    assert_eq!(flow["receipt"]["actual_vendor_cost"]["amount"], "1");
    assert_eq!(flow["receipt"]["artifact_reference"]["redacted"], true);
    for output in [&first, &authorization_records] {
        let text = output.to_string();
        for secret in [
            &auth.operation_key,
            "VERY_PRIVATE_ARTIFACT",
            "VERY_PRIVATE_PROVIDER",
            "VERY_PRIVATE_CREDENTIAL",
            "spend_auth_token_id",
            "source_evidence",
        ] {
            assert!(!text.contains(secret), "leaked {secret}");
        }
    }
    let shown = read(
        &state,
        &format!(
            "/spend/authorizations/show?authorization_id={}",
            auth.decision_id
        ),
    );
    assert_eq!(shown["authorization_record"], *flow);
    // Replaying settlement must not create a duplicate posting or authorization_record.
    assert_eq!(settle(&state, &agent, &auth, 1), settled);
    assert_eq!(read(&state, &url)["transactions"], first["transactions"]);
    std::fs::remove_file(path).ok();
}

#[test]
fn reversing_a_sub_cent_charge_reverses_its_exact_units() {
    let (path, state, agent, auth) = setup_executor_authorization("history-sub-cent-reversal");
    settle(&state, &agent, &auth, 1); // USD 0.001
    let original: hubu_common::ids::LedgerTransactionId = read(&state, "/ledger/transactions")
        ["transactions"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let owner = authenticated_user_context(&state).unwrap().user_id;
    hubu_core::ledger::LedgerService::adjust(
        &mut state.budgets.lock().unwrap(),
        hubu_core::ledger::AccountingAdjustment {
            owner_user_id: owner,
            original_transaction_id: original.clone(),
            expected_previous_transaction_id: original.clone(),
            operation_key: "sub-cent-reversal".into(),
            corrected_cost: hubu_core::ledger::ExactMoney {
                amount: "0".into(),
                scale: 3,
                currency: Currency::Usd,
            },
            reason: "provider refunded the call".into(),
            evidence: "invoice://refund".into(),
        },
    )
    .unwrap();
    let history = read(
        &state,
        &format!(
            "/ledger/transactions?agent_id={}&budget_id={}",
            agent.agent_id,
            auth.budget_hold.as_ref().unwrap().budget_id
        ),
    );
    let rows = history["transactions"].as_array().unwrap();
    let delta = |kind: &str| {
        rows.iter()
            .find(|row| row["kind"] == kind)
            .map(|row| test_amount_units(&row["budget_charge_delta"]))
            .unwrap()
    };
    // The 1,000µ charge and its -1,000µ reversal reconcile with zero coverage.
    assert_eq!(delta("external_provider"), 1000);
    assert_eq!(delta("adjustment"), -1000);
    assert_eq!(
        test_amount_units(&history["coverage"]["consumed_amount"]),
        0
    );
    assert_eq!(
        test_amount_units(&history["coverage"]["recorded_budget_charges"]),
        0
    );
    // The exact recorded charge is exposed, and the rounding evidence is
    // measured against it: 1000µ × 10^12 = 0.001 at scale 18 + 0.
    let original = rows
        .iter()
        .find(|row| row["kind"] == "external_provider")
        .unwrap();
    assert_eq!(
        original["budget_charge_delta"],
        json!({"units": "1000", "scale": 6})
    );
    assert_eq!(original["rounding_delta_amount"], "0");
    let reversal = rows.iter().find(|row| row["kind"] == "adjustment").unwrap();
    assert_eq!(
        reversal["budget_charge_delta"],
        json!({"units": "-1000", "scale": 6})
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn long_correction_chains_reconcile_row_by_row_with_coverage() {
    let (path, state, agent, auth) = setup_executor_authorization("history-long-chain");
    settle(&state, &agent, &auth, 1);
    let owner = authenticated_user_context(&state).unwrap().user_id;
    let original: hubu_common::ids::LedgerTransactionId = read(&state, "/ledger/transactions")
        ["transactions"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let mut previous = original.clone();
    for step in 0..40 {
        // Alternate between sub-cent and whole-cent corrected totals.
        let amount = if step % 2 == 0 { "7" } else { "15" };
        let corrected = hubu_core::ledger::LedgerService::adjust(
            &mut state.budgets.lock().unwrap(),
            hubu_core::ledger::AccountingAdjustment {
                owner_user_id: owner.clone(),
                original_transaction_id: original.clone(),
                expected_previous_transaction_id: previous.clone(),
                operation_key: format!("correction-{step}"),
                corrected_cost: hubu_core::ledger::ExactMoney {
                    amount: amount.into(),
                    scale: 3,
                    currency: Currency::Usd,
                },
                reason: "corrected invoice".into(),
                evidence: format!("invoice://{step}"),
            },
        )
        .unwrap();
        previous = corrected.id;
    }
    let history = read(
        &state,
        &format!(
            "/ledger/transactions?agent_id={}&budget_id={}&limit=100",
            agent.agent_id,
            auth.budget_hold.as_ref().unwrap().budget_id
        ),
    );
    let rows = history["transactions"].as_array().unwrap();
    assert_eq!(rows.len(), 41);
    let cents: i64 = rows
        .iter()
        .map(|row| test_amount_units(&row["budget_charge_delta"]))
        .sum();
    // The final corrected total is USD 0.015, exactly 15,000µ.
    assert_eq!(cents, 15000);
    assert_eq!(
        test_amount_units(&history["coverage"]["recorded_budget_charges"]),
        15000
    );
    assert_eq!(
        test_amount_units(&history["coverage"]["unaccounted_consumption"]),
        0
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn legacy_cent_chain_rows_reconcile_with_coverage_after_a_micro_correction() {
    let (path, state, agent, auth) = setup_executor_authorization("history-legacy-chain");
    settle_precise(&state, &agent, &auth, 31, 4); // USD 0.0031
    let original: hubu_common::ids::LedgerTransactionId = read(&state, "/ledger/transactions")
        ["transactions"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    // Rewrite the posting and balance as a pre-upgrade build recorded them:
    // USD 0.0031 charged as one whole cent (10,000µ after migration).
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let record_json: String = conn
            .query_row(
                "SELECT record_json FROM ledger_transaction_metadata WHERE transaction_id = ?1",
                [original.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let mut legacy: serde_json::Value = serde_json::from_str(&record_json).unwrap();
        let object = legacy.as_object_mut().unwrap();
        object.remove("budget_charge_delta");
        object.remove("budget_charge_scale");
        object.insert("budget_charge_delta_cents".into(), json!(1));
        // 1 cent at scale 18 minus the 0.0031 expense.
        object.insert("rounding_delta_amount".into(), json!("6900000000000000"));
        conn.execute_batch("DROP TRIGGER ledger_metadata_no_update;")
            .unwrap();
        conn.execute(
            "UPDATE ledger_transaction_metadata SET record_json = ?2 WHERE transaction_id = ?1",
            rusqlite::params![original.to_string(), legacy.to_string()],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER ledger_metadata_no_update BEFORE UPDATE ON ledger_transaction_metadata
             BEGIN SELECT RAISE(ABORT, 'ledger metadata is immutable'); END;
             UPDATE budget_balances
             SET consumed_amount = 10000, remaining_amount = remaining_amount - 6900
             WHERE consumed_amount = 3100;",
        )
        .unwrap();
    }
    drop(state);
    let state = ServerState::new_with_db_path(&path).unwrap();
    let owner = authenticated_user_context(&state).unwrap().user_id;
    hubu_core::ledger::LedgerService::adjust(
        &mut state.budgets.lock().unwrap(),
        hubu_core::ledger::AccountingAdjustment {
            owner_user_id: owner,
            original_transaction_id: original.clone(),
            expected_previous_transaction_id: original.clone(),
            operation_key: "post-upgrade-correction".into(),
            corrected_cost: hubu_core::ledger::ExactMoney {
                amount: "50".into(),
                scale: 4,
                currency: Currency::Usd,
            },
            reason: "corrected invoice".into(),
            evidence: "invoice://corrected".into(),
        },
    )
    .unwrap();
    let history = read(
        &state,
        &format!(
            "/ledger/transactions?agent_id={}&budget_id={}",
            agent.agent_id,
            auth.budget_hold.as_ref().unwrap().budget_id
        ),
    );
    let rows = history["transactions"].as_array().unwrap();
    let row = |kind: &str| rows.iter().find(|row| row["kind"] == kind).unwrap();
    assert_eq!(
        row("external_provider")["budget_charge_delta"],
        json!({"units": "1", "scale": 2})
    );
    assert_eq!(
        row("adjustment")["budget_charge_delta"],
        json!({"units": "1900", "scale": 6})
    );
    // The legacy 10,000µ posting and 1,900µ correction add up to 11,900µ.
    let cents: i64 = rows
        .iter()
        .map(|row| test_amount_units(&row["budget_charge_delta"]))
        .sum();
    assert_eq!(cents, 11900);
    assert_eq!(
        test_amount_units(&history["coverage"]["recorded_budget_charges"]),
        11900
    );
    assert_eq!(
        test_amount_units(&history["coverage"]["consumed_amount"]),
        11900
    );
    assert_eq!(
        test_amount_units(&history["coverage"]["unaccounted_consumption"]),
        0
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn budget_coverage_is_full_history_with_linked_signed_corrections() {
    let (path, state, agent, auth) = setup_executor_authorization("history-correction");
    settle(&state, &agent, &auth, 11);
    let original: hubu_common::ids::LedgerTransactionId = read(&state, "/ledger/transactions")
        ["transactions"][0]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let owner = authenticated_user_context(&state).unwrap().user_id;
    hubu_core::ledger::LedgerService::adjust(
        &mut state.budgets.lock().unwrap(),
        hubu_core::ledger::AccountingAdjustment {
            owner_user_id: owner,
            original_transaction_id: original.clone(),
            expected_previous_transaction_id: original.clone(),
            operation_key: "private-correction".into(),
            corrected_cost: hubu_core::ledger::ExactMoney {
                amount: "1".into(),
                scale: 3,
                currency: Currency::Usd,
            },
            reason: "private reason".into(),
            evidence: "private evidence".into(),
        },
    )
    .unwrap();
    let url = format!(
        "/ledger/transactions?agent_id={}&budget_id={}&limit=1",
        agent.agent_id,
        auth.budget_hold.as_ref().unwrap().budget_id
    );
    let first = read(&state, &url);
    assert_eq!(
        test_amount_units(&first["coverage"]["consumed_amount"]),
        1000
    );
    assert_eq!(
        test_amount_units(&first["coverage"]["recorded_budget_charges"]),
        1000
    );
    assert_eq!(first["transactions"][0]["kind"], "adjustment");
    assert_eq!(
        first["transactions"][0]["cost_semantics"],
        "corrected_total"
    );
    assert_eq!(
        test_amount_units(&first["transactions"][0]["budget_charge_delta"]),
        -10000
    );
    assert_eq!(
        first["transactions"][0]["original_transaction_id"],
        original.to_string()
    );
    let second = read(
        &state,
        &format!("{url}&cursor={}", first["next_cursor"].as_str().unwrap()),
    );
    assert_eq!(second["coverage"], first["coverage"]);
    assert_eq!(second["transactions"][0]["kind"], "external_provider");
    assert!(second["next_cursor"].is_null());
    std::fs::remove_file(path).ok();
}

#[test]
fn owned_empty_budget_and_mismatched_filters_are_checked_before_results() {
    let (path, state, agent, auth) = setup_executor_authorization("history-ownership");
    let second = register_agent(
        json!({"name":"other-agent","version":"v1"}).to_string(),
        &state,
    )
    .unwrap();
    let empty = create_test_agent_budget(&state, &second.agent_id, 100);
    let empty = read(
        &state,
        &format!(
            "/ledger/transactions?agent_id={}&budget_id={}",
            second.agent_id, empty.budget.budget_id
        ),
    );
    assert_eq!(empty["transactions"], json!([]));
    assert_eq!(test_amount_units(&empty["coverage"]["consumed_amount"]), 0);
    assert_eq!(
        test_amount_units(&empty["coverage"]["unaccounted_consumption"]),
        0
    );
    for url in [
        format!(
            "/ledger/transactions?agent_id={}&budget_id={}",
            second.agent_id,
            auth.budget_hold.as_ref().unwrap().budget_id
        ),
        format!(
            "/ledger/transactions?agent_id={}&account_id={}",
            agent.agent_id, second.account_id
        ),
        format!(
            "/ledger/transactions?budget_id={}",
            auth.budget_hold.as_ref().unwrap().budget_id
        ),
        "/ledger/transactions?owner_user_id=another".into(),
        "/spend/authorizations/show?authorization_id=unknown".into(),
        // Unreleased history names are removed rather than aliased.
        "/spend/workflows".into(),
        "/spend/workflows/show?workflow_id=unknown".into(),
        format!(
            "/spend/authorizations/show?workflow_id={}",
            auth.decision_id
        ),
    ] {
        assert_ne!(
            route(authenticated_get_request(&url), &state).status,
            200,
            "{url}"
        );
    }
    assert_eq!(
        read(
            &state,
            &format!("/spend/authorizations?account_id={}", second.account_id)
        )["authorization_records"],
        json!([])
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn authorization_record_lookup_decodes_private_key_but_returns_only_public_identity() {
    let (path, state, agent, auth) = setup_executor_authorization("history + & % 雪");
    let encoded: String = auth
        .operation_key
        .bytes()
        .map(|b| format!("%{b:02X}"))
        .collect();
    let shown = read(
        &state,
        &format!(
            "/spend/authorizations/show?agent_id={}&operation_key={encoded}",
            agent.agent_id
        ),
    );
    assert_eq!(shown["authorization_record"]["id"], auth.decision_id);
    assert!(!shown.to_string().contains(&auth.operation_key));
    assert!(!shown.to_string().contains("operation_key"));
    assert!(parse_request(
        "GET /spend/authorizations?limit=1&%6cimit=2 HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )
    .is_err());
    let mixed = format!(
        "/spend/authorizations/show?authorization_id={}&agent_id={}",
        auth.decision_id, agent.agent_id
    );
    assert_ne!(route(authenticated_get_request(&mixed), &state).status, 200);
    let claim = claim_executor_spend(json!({"spend_auth_token_id":auth.auth_token_id,"account_id":agent.account_id,"amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),"merchant":"gongbu.image"}).to_string(),&state).unwrap();
    finalize_executor_spend(
        json!({"claim_id":claim.claim_id}).to_string(),
        &state,
        false,
    )
    .unwrap();
    let released = read(
        &state,
        &format!(
            "/spend/authorizations?agent_id={}&status=released",
            agent.agent_id
        ),
    );
    assert_eq!(
        released["authorization_records"].as_array().unwrap().len(),
        1
    );
    assert!(released["authorization_records"][0]["receipt"].is_null());
    assert!(released["authorization_records"][0]["claim"]["finalized_at"].is_string());
    assert_eq!(
        read(&state, "/ledger/transactions")["transactions"],
        json!([])
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn history_never_crosses_owner_boundaries_even_with_known_public_ids() {
    let (path, state, alice, auth) = setup_executor_authorization("history-two-owners");
    settle(&state, &alice, &auth, 1);
    let alice_owner = authenticated_user_context(&state).unwrap().user_id;
    init(
        json!({"username":"bob-history","display_name":"Bob","email":"bob-history@example.com"})
            .to_string(),
        &state,
    )
    .unwrap();
    let bob = register_agent(
        json!({"name":"bob-history-agent","version":"v1"}).to_string(),
        &state,
    )
    .unwrap();
    let bob_budget = create_test_agent_budget(&state, &bob.agent_id, 100);
    assert_eq!(
        read(&state, "/ledger/transactions")["transactions"],
        json!([])
    );
    assert_eq!(
        read(&state, "/spend/authorizations")["authorization_records"],
        json!([])
    );
    for query in [
        format!("/ledger/transactions?agent_id={}", alice.agent_id),
        format!("/ledger/transactions?account_id={}", alice.account_id),
        format!(
            "/ledger/transactions?agent_id={}&budget_id={}",
            bob.agent_id,
            auth.budget_hold.as_ref().unwrap().budget_id
        ),
        format!(
            "/spend/authorizations/show?authorization_id={}",
            auth.decision_id
        ),
        format!(
            "/spend/authorizations/show?agent_id={}&operation_key={}",
            alice.agent_id, auth.operation_key
        ),
    ] {
        assert_ne!(
            route(authenticated_get_request(&query), &state).status,
            200,
            "{query}"
        );
    }
    assert_eq!(
        read(
            &state,
            &format!(
                "/ledger/transactions?agent_id={}&budget_id={}",
                bob.agent_id, bob_budget.budget.budget_id
            )
        )["coverage"]["consumed_amount"]["units"],
        "0"
    );
    state.auth.select_owner_user(&alice_owner).unwrap();
    assert_eq!(
        read(&state, "/ledger/transactions")["transactions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn authorization_record_uses_final_authorization_outcome_after_human_approval_or_denial() {
    let (path, state, agent, pending) = setup_pending_approval_with_lease_config_and_merchant(
        "history-approval",
        LeaseConfig::default(),
        "/spend/authorize",
        "gongbu.image",
    );
    let id = pending.body["decision_id"].as_str().unwrap();
    assert_eq!(
        read(&state, "/spend/authorizations?status=needs_approval")["authorization_records"][0]
            ["id"],
        id
    );
    let approved = route(
        approval_json_request(json!({"approval_request_id":id,"decision":"approve"})),
        &state,
    );
    assert_eq!(approved.status, 200, "{}", approved.body);
    let shown = read(
        &state,
        &format!("/spend/authorizations/show?authorization_id={id}"),
    );
    assert_eq!(shown["authorization_record"]["decision"], "allow");
    assert_eq!(
        shown["authorization_record"]["policy_decision"],
        "needs_approval"
    );
    assert_eq!(shown["authorization_record"]["status"], "authorized");
    let claim = claim_executor_spend(json!({"spend_auth_token_id":approved.body["auth_token_id"],"account_id":agent.account_id,"amount":{"units":"6000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),"merchant":"gongbu.image"}).to_string(),&state).unwrap();
    finalize_executor_spend(
        json!({"claim_id":claim.claim_id,"receipt":precise_settlement_receipt_json(1,3)})
            .to_string(),
        &state,
        true,
    )
    .unwrap();
    assert_eq!(
        read(
            &state,
            &format!(
                "/spend/authorizations/show?agent_id={}&operation_key=history-approval-operation",
                agent.agent_id
            )
        )["authorization_record"]["status"],
        "settled"
    );
    let denied = route(
        authenticated_json_request(
            "/spend/authorize",
            json!({"operation_key":"denied-human","account_id":agent.account_id,"amount": "6.00","merchant":"gongbu.image","reason":"needs approval"}),
        ),
        &state,
    );
    assert_eq!(denied.body["decision"], "needs_approval");
    let rejected = route(
        approval_json_request(
            json!({"approval_request_id":denied.body["decision_id"],"decision":"deny"}),
        ),
        &state,
    );
    assert_eq!(rejected.status, 200);
    assert_eq!(
        read(&state, "/spend/authorizations?status=needs_approval")["authorization_records"],
        json!([])
    );
    assert_ne!(
        route(
            authenticated_get_request(&format!(
                "/spend/authorizations/show?authorization_id={}",
                denied.body["decision_id"].as_str().unwrap()
            )),
            &state
        )
        .status,
        200
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn budget_denial_is_not_reported_as_authorized_and_expired_claim_requires_reconciliation() {
    let mut config = LeaseConfig::default();
    config
        .lease_profiles
        .get_mut("default")
        .unwrap()
        .claim_ttl_seconds = 1;
    let (path, state, agent, auth) =
        setup_executor_authorization_with_lease_config("history-expiry", config);
    let denied = route(
        authenticated_json_request(
            "/spend/authorize",
            json!({"operation_key":"budget-denied","account_id":agent.account_id,"amount": "0.01","merchant":"gongbu.image","reason":"no remaining budget"}),
        ),
        &state,
    );
    assert_eq!(denied.body["decision"], "deny");
    assert_eq!(
        read(&state, "/spend/authorizations")["authorization_records"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    claim_executor_spend(json!({"spend_auth_token_id":auth.auth_token_id,"account_id":agent.account_id,"amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),"merchant":"gongbu.image"}).to_string(),&state).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let reconciliation = read(
        &state,
        "/spend/authorizations?status=reconciliation_required",
    );
    assert_eq!(
        reconciliation["authorization_records"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(reconciliation["authorization_records"][0]["receipt"].is_null());
    assert_eq!(
        read(
            &state,
            &format!(
                "/ledger/transactions?agent_id={}&budget_id={}",
                agent.agent_id,
                auth.budget_hold.as_ref().unwrap().budget_id
            )
        )["coverage"]["pending_hold_count"],
        1
    );
    assert_eq!(
        read(&state, "/ledger/transactions")["transactions"],
        json!([])
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn inconsistent_historical_linkage_is_unassigned_and_cannot_reveal_foreign_ids() {
    let (path, state, alice, auth) = setup_executor_authorization("history-bad-linkage");
    settle(&state, &alice, &auth, 1);
    let alice_owner = authenticated_user_context(&state).unwrap().user_id;
    init(json!({"username":"other-linkage-owner","display_name":"Other owner","email":"other-linkage@example.com"}).to_string(),&state).unwrap();
    let bob = register_agent(
        json!({"name":"other-linkage-agent","version":"v1"}).to_string(),
        &state,
    )
    .unwrap();
    let bob_budget = create_test_agent_budget(&state, &bob.agent_id, 100);
    let bob_context = authenticated_user_context(&state).unwrap();
    let bob_agent = resolve_agent_id_for_user(&bob.agent_id, &bob_context, &state).unwrap();
    let bob_account = state
        .registration
        .lock()
        .unwrap()
        .account_for_agent(&bob_agent)
        .unwrap()
        .unwrap()
        .id;
    let bob_budget_id = resolve_budget_id_for_user(
        &bob_budget.budget.budget_id,
        &bob_context,
        &ReadScope::Owner,
        &state,
    )
    .unwrap();
    state.auth.select_owner_user(&alice_owner).unwrap();
    // Fault injection only: simulate an inconsistent pre-existing evidence row.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT record_json FROM ledger_transaction_metadata",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mut metadata: Value = serde_json::from_str(&raw).unwrap();
    metadata["agent_id"] = json!(bob_agent);
    metadata["agent_account_id"] = json!(bob_account);
    metadata["context"]["agent_id"] = json!(bob_agent);
    metadata["context"]["agent_account_id"] = json!(bob_account);
    metadata["context"]["budget_id"] = json!(bob_budget_id);
    conn.execute_batch("DROP TRIGGER ledger_metadata_no_update")
        .unwrap();
    conn.execute(
        "UPDATE ledger_transaction_metadata SET record_json=?1",
        [metadata.to_string()],
    )
    .unwrap();
    let all = read(&state, "/ledger/transactions");
    assert!(all["transactions"][0]["agent_id"].is_null());
    assert!(all["transactions"][0]["budget_id"].is_null());
    assert_eq!(
        all["transactions"][0]["coverage"]["missing_evidence"],
        json!(["invalid_governed_context"])
    );
    assert!(!all.to_string().contains(&bob.agent_id));
    assert!(!all.to_string().contains(&bob.account_id));
    assert!(!all.to_string().contains(&bob_budget.budget.budget_id));
    let scoped = read(
        &state,
        &format!(
            "/ledger/transactions?agent_id={}&budget_id={}",
            alice.agent_id,
            auth.budget_hold.as_ref().unwrap().budget_id
        ),
    );
    assert_eq!(scoped["transactions"], json!([]));
    assert_eq!(
        test_amount_units(&scoped["coverage"]["recorded_budget_charges"]),
        0
    );
    assert_eq!(
        test_amount_units(&scoped["coverage"]["unaccounted_consumption"]),
        1000
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn two_providers_for_one_task_have_independent_receipts_and_postings() {
    let path = std::env::temp_dir().join(format!(
        "hubu-history-two-providers-{}.sqlite",
        UserId::new()
    ));
    let state = ServerState::new_with_db_path(&path).unwrap();
    init(
        json!({"display_name":"Two provider owner","email":"providers@example.com"}).to_string(),
        &state,
    )
    .unwrap();
    let agent = register_agent(
        json!({"name":"two-provider-agent","version":"v1"}).to_string(),
        &state,
    )
    .unwrap();
    add_policy(
        json!({"agent_id":agent.agent_id,"daily_limit": "5.00"}).to_string(),
        &state,
    )
    .unwrap();
    let budget = create_test_agent_budget(&state, &agent.agent_id, 1000);
    for (index, scope) in trusted_execution_scope_catalog().iter().take(2).enumerate() {
        let key = format!("independent-private-operation-{index}");
        let selector = scope_as_selector(scope);
        let auth=authorize_spend(json!({"operation_key":key,"account_id":agent.account_id,"amount": "1.00","execution_scope":selector,"reason":"compare image providers","task_id":"private-shared-task"}).to_string(),&state).unwrap();
        let claim = claim_executor_spend(json!({"spend_auth_token_id":auth.auth_token_id,"account_id":agent.account_id,"amount":{"units":"1000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),"execution_scope":scope}).to_string(),&state).unwrap();
        finalize_executor_spend(json!({"claim_id":claim.claim_id,"receipt":precise_settlement_receipt_json((index+1) as i64,3)}).to_string(),&state,true,).unwrap();
    }
    let output = read(
        &state,
        &format!(
            "/spend/authorizations?agent_id={}&status=settled",
            agent.agent_id
        ),
    );
    let rows = output["authorization_records"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0]["id"], rows[1]["id"]);
    assert_ne!(rows[0]["provider"], rows[1]["provider"]);
    assert_ne!(
        rows[0]["receipt"]["settlement_id"],
        rows[1]["receipt"]["settlement_id"]
    );
    assert_ne!(
        rows[0]["ledger_transaction_ids"],
        rows[1]["ledger_transaction_ids"]
    );
    assert_eq!(rows[0]["task_reference"], rows[1]["task_reference"]);
    assert_eq!(rows[0]["task_reference"]["redacted"], true);
    assert!(!output.to_string().contains("private-shared-task"));
    let history = read(
        &state,
        &format!(
            "/ledger/transactions?agent_id={}&budget_id={}&limit=1",
            agent.agent_id, budget.budget.budget_id
        ),
    );
    // 0.001 + 0.002 is recorded exactly (3000µ) and projects up to 1 cent.
    assert_eq!(
        test_amount_units(&history["coverage"]["consumed_amount"]),
        3000
    );
    assert_eq!(
        test_amount_units(&history["coverage"]["recorded_budget_charges"]),
        3000
    );
    assert_eq!(
        test_amount_units(&history["coverage"]["unaccounted_consumption"]),
        0
    );
    assert!(history["next_cursor"].is_string());
    std::fs::remove_file(path).ok();
}

#[test]
fn corrupt_authorization_record_agent_reference_never_discloses_foreign_public_identity() {
    let (path, state, alice, auth) = setup_executor_authorization("history-foreign-decision");
    let owner = authenticated_user_context(&state).unwrap().user_id;
    init(json!({"username":"foreign-authorization-owner","display_name":"Foreign authorization record owner","email":"foreign-authorization@example.com"}).to_string(),&state).unwrap();
    let bob = register_agent(
        json!({"name":"foreign-authorization-agent","version":"v1"}).to_string(),
        &state,
    )
    .unwrap();
    let bob_id = resolve_agent_id_for_user(
        &bob.agent_id,
        &authenticated_user_context(&state).unwrap(),
        &state,
    )
    .unwrap();
    let account = state
        .registration
        .lock()
        .unwrap()
        .account_for_agent(&bob_id)
        .unwrap()
        .unwrap()
        .id;
    state.auth.select_owner_user(&owner).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT request_json FROM spend_decisions WHERE id=?1",
            [&auth.decision_id],
            |r| r.get(0),
        )
        .unwrap();
    let mut request: Value = serde_json::from_str(&raw).unwrap();
    request["agent_id"] = json!(bob_id);
    request["agent_account_id"] = json!(account);
    conn.execute_batch("DROP TRIGGER spend_decisions_no_update")
        .unwrap();
    conn.execute(
        "UPDATE spend_decisions SET agent_id=?1,request_json=?2 WHERE id=?3",
        rusqlite::params![bob_id.to_string(), request.to_string(), auth.decision_id],
    )
    .unwrap();
    assert_eq!(
        read(&state, "/spend/authorizations")["authorization_records"],
        json!([])
    );
    for path in [
        format!(
            "/spend/authorizations/show?authorization_id={}",
            auth.decision_id
        ),
        format!(
            "/spend/authorizations/show?agent_id={}&operation_key={}",
            alice.agent_id, auth.operation_key
        ),
    ] {
        let response = route(authenticated_get_request(&path), &state);
        assert_ne!(response.status, 200);
        assert!(!response.body.to_string().contains(&bob.agent_id));
        assert!(!response.body.to_string().contains(&bob.account_id));
    }
    std::fs::remove_file(path).ok();
}

#[test]
fn ledger_context_requires_actual_hold_budget_and_version() {
    let (path, state, agent, auth) = setup_executor_authorization("history-hold-linkage");
    settle(&state, &agent, &auth, 1);
    revoke_budget(
        json!({"budget_id":auth.budget_hold.as_ref().unwrap().budget_id}).to_string(),
        &state,
    )
    .unwrap();
    let other = create_budget(
        json!({"agent_id":agent.agent_id,"amount": "1.00","starting_at":"2999-01-01T00:00:00Z"})
            .to_string(),
        &state,
    )
    .unwrap();
    let user = authenticated_user_context(&state).unwrap();
    let other_id =
        resolve_budget_id_for_user(&other.budget.budget_id, &user, &ReadScope::Owner, &state)
            .unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let original: String = conn
        .query_row(
            "SELECT record_json FROM ledger_transaction_metadata",
            [],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute_batch("DROP TRIGGER ledger_metadata_no_update")
        .unwrap();
    for field in ["budget_id", "budget_version_id"] {
        let mut metadata: Value = serde_json::from_str(&original).unwrap();
        metadata["context"][field] = if field == "budget_id" {
            json!(other_id)
        } else {
            json!(BudgetVersionId::new())
        };
        conn.execute(
            "UPDATE ledger_transaction_metadata SET record_json=?1",
            [metadata.to_string()],
        )
        .unwrap();
        let ownerwide = read(&state, "/ledger/transactions");
        assert!(ownerwide["transactions"][0]["budget_id"].is_null());
        assert!(ownerwide["transactions"][0]["budget_version_id"].is_null());
        assert_eq!(
            ownerwide["transactions"][0]["coverage"]["missing_evidence_count"],
            1
        );
        let old = read(
            &state,
            &format!(
                "/ledger/transactions?agent_id={}&budget_id={}",
                agent.agent_id,
                auth.budget_hold.as_ref().unwrap().budget_id
            ),
        );
        assert_eq!(
            test_amount_units(&old["coverage"]["unaccounted_consumption"]),
            1000
        );
        let wrong = read(
            &state,
            &format!(
                "/ledger/transactions?agent_id={}&budget_id={}",
                agent.agent_id, other.budget.budget_id
            ),
        );
        assert_eq!(wrong["transactions"], json!([]));
        assert_eq!(
            test_amount_units(&wrong["coverage"]["recorded_budget_charges"]),
            0
        );
    }
    std::fs::remove_file(path).ok();
}

#[test]
fn read_only_history_projects_unclaimed_expiry_consistently() {
    let config = LeaseConfig {
        authorization_ttl_seconds: 1,
        ..LeaseConfig::default()
    };
    let (path, state, agent, auth) =
        setup_executor_authorization_with_lease_config("history-unclaimed-expiry", config);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let shown = read(
        &state,
        &format!(
            "/spend/authorizations/show?authorization_id={}",
            auth.decision_id
        ),
    );
    assert_eq!(shown["authorization_record"]["status"], "expired");
    assert_eq!(
        shown["authorization_record"]["budget_hold"]["status"],
        "expired"
    );
    let ledger = read(
        &state,
        &format!(
            "/ledger/transactions?agent_id={}&budget_id={}",
            agent.agent_id,
            auth.budget_hold.as_ref().unwrap().budget_id
        ),
    );
    assert_eq!(ledger["coverage"]["pending_hold_count"], 0);
    // Reads project effective state without mutating the persisted hold.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let status: String = conn
        .query_row("SELECT status FROM budget_holds", [], |r| r.get(0))
        .unwrap();
    assert_eq!(status, "frozen");
    std::fs::remove_file(path).ok();
}

#[test]
fn watch_is_read_only_and_projects_frozen_then_exact_settlement() {
    let (path, state, agent, auth) = setup_executor_authorization("watch-settle");
    let before = read(&state, "/watch");
    let row = &before["rows"][0];
    assert_eq!(row["agent_id"], agent.agent_id);
    assert_eq!(row["state"], "ALLOW");
    assert_eq!(test_amount_units(&row["frozen"]), 5000000);
    assert_eq!(
        test_amount_units(&before["recent_events"][0]["reserved"]),
        5000000
    );
    assert_eq!(test_amount_units(&row["limit"]), 5000000);
    assert_eq!(before["recent_events"].as_array().unwrap().len(), 1);
    assert_eq!(read(&state, "/watch")["rows"], before["rows"]);
    settle(&state, &agent, &auth, 1);
    let after = read(&state, "/watch");
    assert_eq!(test_amount_units(&after["rows"][0]["frozen"]), 0);
    assert_eq!(test_amount_units(&after["rows"][0]["consumed"]), 1000);
    assert_eq!(after["recent_events"][0]["settled_cost"]["amount"], "1");
    assert_eq!(after["recent_events"][0]["settled_cost"]["scale"], 3);
    assert_eq!(after["recent_events"].as_array().unwrap().len(), 1);
    assert_eq!(
        after["recent_events"][0]["id"],
        before["recent_events"][0]["id"]
    );
    let serialized = after.to_string();
    for secret in [
        "VERY_PRIVATE",
        "operation_key",
        "auth_token",
        "artifact_reference",
        "purpose_reference",
    ] {
        assert!(!serialized.contains(secret), "{secret}");
    }
    std::fs::remove_file(path).ok();
}

#[test]
fn watch_pending_then_denied_names_rule_and_is_owner_scoped() {
    let (path, state, agent, pending) = setup_pending_approval_with_lease_config_and_merchant(
        "watch-approval",
        LeaseConfig::default(),
        "/spend/authorize",
        "gongbu.image",
    );
    let before = read(&state, "/watch");
    assert_eq!(before["rows"][0]["state"], "APPROVAL");
    assert_eq!(before["recent_events"][0]["rule_ids"], json!([]));
    let denied = route(
        approval_json_request(
            json!({"approval_request_id":pending.body["decision_id"],"decision":"deny"}),
        ),
        &state,
    );
    assert_eq!(denied.status, 200);
    let after = read(&state, "/watch");
    assert_eq!(after["rows"][0]["state"], "BLOCKED");
    assert_eq!(after["recent_events"][0]["status"], "denied");
    assert_eq!(after["rows"][0]["agent_id"], agent.agent_id);
    let allowed = route(
        authenticated_json_request(
            "/spend/authorize",
            json!({"operation_key":"watch-after-denial", "account_id":agent.account_id, "amount": "1.00", "merchant":"gongbu.image", "reason":"draft"}),
        ),
        &state,
    );
    assert_eq!(allowed.status, 200);
    assert_eq!(read(&state, "/watch")["rows"][0]["state"], "ALLOW");
    let blocked = route(
        authenticated_json_request(
            "/spend/authorize",
            json!({"operation_key":"watch-rule-denial", "account_id":agent.account_id, "amount": "1.00", "merchant":"blocked-merchant", "reason":"private reason"}),
        ),
        &state,
    );
    assert_eq!(blocked.status, 200);
    let blocked_watch = read(&state, "/watch");
    assert_eq!(blocked_watch["rows"][0]["state"], "BLOCKED");
    assert_eq!(blocked_watch["recent_events"][0]["denial_kind"], "policy");
    assert_eq!(
        blocked_watch["recent_events"][0]["rule_ids"],
        json!(["deny_blocked_merchant"])
    );
    init(
        json!({"username":"watch-other", "display_name":"Other"}).to_string(),
        &state,
    )
    .unwrap();
    assert_eq!(read(&state, "/watch")["rows"], json!([]));
    assert_eq!(read(&state, "/watch")["recent_events"], json!([]));
    assert_ne!(route(public_request("GET", "/watch"), &state).status, 200);
    std::fs::remove_file(path).ok();
}

#[test]
fn watch_selects_operation_budget_and_excludes_revoked_historical_caps() {
    let (path, state, agent, auth) = setup_executor_authorization("watch-budget-selection");
    // Normal creation forbids overlapping allocations for one agent/currency.
    let past = create_budget(
        json!({"agent_id":agent.agent_id, "amount": "2.00",
        "starting_at":"2020-01-01T00:00:00Z", "ending_before":"2020-01-02T00:00:00Z"})
        .to_string(),
        &state,
    )
    .unwrap();
    revoke_budget(
        json!({"budget_id":past.budget.budget_id}).to_string(),
        &state,
    )
    .unwrap();
    let snapshot = read(&state, "/watch?currency=USD");
    let row = &snapshot["rows"][0];
    assert_eq!(row["budget_count"], 1);
    assert_eq!(row["budget_selection"], "operation");
    assert_eq!(
        row["budget_id"],
        auth.budget_hold.as_ref().unwrap().budget_id
    );
    assert_eq!(test_amount_units(&row["frozen"]), 5000000);
    assert_eq!(test_amount_units(&row["available"]), 0);
    assert_ne!(row["budget_id"], past.budget.budget_id);
    std::fs::remove_file(path).ok();
}

#[test]
fn watch_projects_expired_unclaimed_capacity_without_housekeeping_writes() {
    let config = LeaseConfig {
        authorization_ttl_seconds: 1,
        ..LeaseConfig::default()
    };
    let (path, state, _agent, _auth) =
        setup_executor_authorization_with_lease_config("watch-unclaimed-expiry", config);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let watch = read(&state, "/watch");
    assert_eq!(watch["recent_events"][0]["status"], "expired");
    assert_eq!(test_amount_units(&watch["rows"][0]["frozen"]), 0);
    assert_eq!(test_amount_units(&watch["rows"][0]["available"]), 5000000);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let persisted: (String, i64, i64) = conn.query_row("SELECT h.status,b.frozen_amount,b.remaining_amount FROM budget_holds h JOIN budget_balances b ON b.budget_id=h.budget_id", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
    assert_eq!(persisted, ("frozen".into(), 5_000_000, 0));
    std::fs::remove_file(path).ok();
}

#[test]
fn watch_keeps_expired_claimed_uncertainty_frozen() {
    let mut config = LeaseConfig::default();
    config
        .lease_profiles
        .get_mut("default")
        .unwrap()
        .claim_ttl_seconds = 1;
    let (path, state, agent, auth) =
        setup_executor_authorization_with_lease_config("watch-claimed-expiry", config);
    claim_executor_spend(json!({"spend_auth_token_id":auth.auth_token_id,"account_id":agent.account_id,"amount":{"units":"5000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),"merchant":"gongbu.image"}).to_string(), &state).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let watch = read(&state, "/watch");
    assert_eq!(
        watch["recent_events"][0]["status"],
        "reconciliation_required"
    );
    assert_eq!(test_amount_units(&watch["rows"][0]["frozen"]), 5000000);
    assert_eq!(test_amount_units(&watch["rows"][0]["available"]), 0);
    std::fs::remove_file(path).ok();
}

#[test]
fn watch_newer_reservation_remains_visible_with_older_pending_approval() {
    let (path, state, agent, _pending) = setup_pending_approval_with_lease_config_and_merchant(
        "watch-newest",
        LeaseConfig::default(),
        "/spend/authorize",
        "gongbu.image",
    );
    let allowed = route(
        authenticated_json_request(
            "/spend/authorize",
            json!({"operation_key":"watch-newer-allow", "account_id":agent.account_id, "amount": "1.00","merchant":"gongbu.image", "reason":"draft"}),
        ),
        &state,
    );
    assert_eq!(allowed.body["decision"], "allow");
    let watch = read(&state, "/watch");
    assert_eq!(watch["rows"][0]["state"], "APPROVAL");
    assert_eq!(watch["recent_events"][0]["id"], allowed.body["decision_id"]);
    assert_eq!(
        test_amount_units(&watch["recent_events"][0]["reserved"]),
        1000000
    );
    assert_eq!(watch["recent_events"][0]["status"], "authorized");
    std::fs::remove_file(path).ok();
}

#[test]
fn watch_current_version_limit_and_global_feed_cap_budget_denials() {
    let (path, state, agent, auth) = setup_executor_authorization("watch-feed-cap");
    let budget_id = auth.budget_hold.as_ref().unwrap().budget_id.clone();
    let updated = update_budget_limit_at(
        &budget_id,
        json!({"amount_limit": "7.00","expected_revision":1}).to_string(),
        &state,
        Utc::now(),
    )
    .unwrap();
    assert_eq!(updated.current_budget.current_revision, 2);
    assert_eq!(
        read(&state, "/watch")["rows"][0]["limit"]["units"],
        "7000000"
    );
    let second = register_agent(
        json!({"name":"watch-second-agent","version":"v1"}).to_string(),
        &state,
    )
    .unwrap();
    add_policy(
        json!({"agent_id":second.agent_id,"daily_limit": "5.00"}).to_string(),
        &state,
    )
    .unwrap();
    create_test_agent_budget(&state, &second.agent_id, 500);
    let second_auth = route(
        authenticated_json_request(
            "/spend/authorize",
            json!({"operation_key":"watch-second","account_id":second.account_id,"amount": "0.10","merchant":"gongbu.image","reason":"draft"}),
        ),
        &state,
    );
    assert_eq!(second_auth.status, 200);
    let combined = read(&state, "/watch");
    assert_eq!(combined["recent_events"].as_array().unwrap().len(), 2);
    assert_eq!(combined["recent_events"][0]["agent_id"], second.agent_id);
    assert_eq!(combined["recent_events"][1]["agent_id"], agent.agent_id);
    for i in 0..12 {
        let denied = route(
            authenticated_json_request(
                "/spend/authorize",
                json!({"operation_key":format!("watch-cap-{i}"),"account_id":agent.account_id,"amount": "2.01","merchant":"gongbu.image","reason":"draft"}),
            ),
            &state,
        );
        assert_eq!(denied.status, 200);
        assert_eq!(denied.body["decision"], "deny");
    }
    let projection = read(&state, "/watch");
    let events = projection["recent_events"].as_array().unwrap();
    assert_eq!(events.len(), 10);
    for event in events {
        assert_eq!(event["denial_kind"], "budget");
        assert_eq!(event["rule_ids"], json!([]));
        assert_eq!(event["agent_id"], agent.agent_id);
        assert!(event["agent_name"].is_string());
        assert!(event["denial_reason"].is_null());
    }
    let dates: Vec<_> = events
        .iter()
        .map(|e| DateTime::parse_from_rfc3339(e["created_at"].as_str().unwrap()).unwrap())
        .collect();
    assert!(dates.windows(2).all(|p| p[0] >= p[1]));
    assert_eq!(
        route(authenticated_get_request("/watch?currency=eur"), &state).status,
        400
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn watch_overrun_limit_is_version_limit_not_balance_sum() {
    let (path, state, agent, auth) = setup_executor_authorization("watch-overrun");
    settle(&state, &agent, &auth, 5000);
    // Fault injection: an existing accounting overrun must not rewrite the
    // configured limit merely because remaining capacity is saturated at zero.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("UPDATE budget_balances SET consumed_amount=10000000 WHERE budget_id IN (SELECT budget_id FROM budget_holds WHERE spend_decision_id=?1)",[auth.decision_id.clone()]).unwrap();
    let projection = read(&state, "/watch");
    let row = &projection["rows"][0];
    assert_eq!(test_amount_units(&row["limit"]), 5000000);
    assert_eq!(test_amount_units(&row["consumed"]), 10000000);
    assert_eq!(test_amount_units(&row["available"]), 0);
    assert_ne!(
        test_amount_units(&row["limit"]),
        test_amount_units(&row["consumed"])
            + test_amount_units(&row["frozen"])
            + test_amount_units(&row["available"])
    );
    std::fs::remove_file(path).ok();
}

#[test]
fn quote_settlement_preserves_provenance_and_never_claims_provider_actual_cost() {
    let (path, state, agent, auth) = setup_executor_authorization("history-quote");
    let claim = claim_executor_spend(json!({"spend_auth_token_id":auth.auth_token_id,"account_id":agent.account_id,"amount":auth.budget_hold.as_ref().unwrap().amount,"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),"merchant":"gongbu.image"}).to_string(), &state).unwrap();
    let mut receipt = precise_settlement_receipt_json(160, 4);
    receipt["cost_basis"] = json!("frozen_quote");
    let request = json!({"claim_id":claim.claim_id,"receipt":receipt}).to_string();
    let settled = finalize_executor_spend(request.clone(), &state, true).unwrap();
    assert_eq!(settled["receipt"]["cost_basis"], "frozen_quote");
    assert_eq!(settled["receipt"]["settlement_amount"]["amount"], 160);
    assert!(settled["receipt"]["provider_actual_cost"].is_null());
    assert_eq!(
        finalize_executor_spend(request, &state, true,).unwrap(),
        settled
    );
    let shown = read(
        &state,
        &format!(
            "/spend/authorizations/show?authorization_id={}",
            auth.decision_id
        ),
    );
    let saved = &shown["authorization_record"]["receipt"];
    assert_eq!(saved["cost_basis"], "frozen_quote");
    assert_eq!(
        saved["settlement_amount"],
        json!({"amount":"160","scale":4,"currency":"usd"})
    );
    assert!(saved["provider_actual_cost"].is_null());
    // The cost basis participates in receipt identity: changing it is not a replay.
    receipt["cost_basis"] = json!("provider_reported");
    assert!(finalize_executor_spend(
        json!({"claim_id":claim.claim_id,"receipt":receipt}).to_string(),
        &state,
        true,
    )
    .is_err());
    std::fs::remove_file(path).ok();
}

#[test]
fn spend_summary_totals_latest_corrections_by_merchant_agent_and_day() {
    use super::credential_routes::{
        confirm, open_session, pending_agent, session_post, temp_state,
    };
    let (path, state) = temp_state("session-summary");
    let (credential, registered) = pending_agent(&state, "summary-agent", 71);
    let agent_id = registered["agent_id"].as_str().unwrap();
    assert_eq!(confirm(&state, agent_id).status, 200);
    let sessions = [
        open_session(&state, &credential.token),
        open_session(&state, &credential.token),
    ];
    assert_ne!(sessions[0], sessions[1]);
    let idle = register_agent(
        json!({"name":"summary-idle-agent","version":"v1"}).to_string(),
        &state,
    )
    .unwrap();
    add_policy(
        json!({"agent_id":agent_id,"daily_limit": "5.00"}).to_string(),
        &state,
    )
    .unwrap();
    let budget_id = create_test_agent_budget(&state, agent_id, 1000)
        .budget
        .budget_id;
    let empty = read(&state, "/ledger/summary");
    assert_eq!(empty["totals"], json!([]));
    assert_eq!(empty["daily"]["days"], 30);
    let catalog = trusted_execution_scope_catalog();
    for (index, scope) in catalog.iter().take(2).enumerate() {
        let selector = scope_as_selector(scope);
        let auth = session_post(
            &state,
            "/spend/authorize",
            &credential.token,
            &sessions[index],
            json!({"operation_key":format!("summary-{index}"), "amount":"1.00", "execution_scope":selector, "reason":"summary"}),
        );
        assert_eq!(auth.status, 200, "{}", auth.body);
        let claim = claim_executor_spend(json!({"spend_auth_token_id":auth.body["auth_token_id"],"account_id":registered["account_id"],"amount":{"units":"1000000","scale":6,"currency":"usd"},"contract_version":EXECUTOR_CONTRACT,"target":"image_generation/local-mock/fixture/image-v1","cost_hash":"a".repeat(64),"execution_scope":scope}).to_string(),&state).unwrap();
        finalize_executor_spend(json!({"claim_id":claim.claim_id,"receipt":precise_settlement_receipt_json((index+1) as i64,3)}).to_string(),&state,true,).unwrap();
    }
    // Correct the first merchant's USD 0.001 twice; only the latest total counts.
    let first_merchant = &catalog[0].billing_merchant.id;
    let postings = read(&state, "/ledger/transactions")["transactions"].clone();
    let original: hubu_common::ids::LedgerTransactionId = postings
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["effective_cost"]["amount"] == "1")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let owner = authenticated_user_context(&state).unwrap().user_id;
    let mut previous = original.clone();
    for (step, amount) in ["9", "7"].into_iter().enumerate() {
        previous = hubu_core::ledger::LedgerService::adjust(
            &mut state.budgets.lock().unwrap(),
            hubu_core::ledger::AccountingAdjustment {
                owner_user_id: owner.clone(),
                original_transaction_id: original.clone(),
                expected_previous_transaction_id: previous.clone(),
                operation_key: format!("summary-correction-{step}"),
                corrected_cost: hubu_core::ledger::ExactMoney {
                    amount: amount.into(),
                    scale: 3,
                    currency: Currency::Usd,
                },
                reason: "corrected invoice".into(),
                evidence: format!("invoice://summary-{step}"),
            },
        )
        .unwrap()
        .id;
    }
    let summary = read(&state, "/ledger/summary?days=7");
    // 0.007 (corrected) + 0.002, exact, one chain each.
    assert_eq!(
        summary["totals"],
        json!([{"amount":{"amount":"9","scale":3,"currency":"usd","display":"0.009"},"chain_count":2}])
    );
    assert_eq!(summary["by_session"].as_array().unwrap().len(), 2);
    for (index, session) in sessions.iter().enumerate() {
        let ledger = read(&state, &format!("/ledger/transactions?agent_id={agent_id}&budget_id={budget_id}&session_id={session}"));
        let rows = ledger["transactions"].as_array().unwrap();
        assert_eq!(rows.len(), [3, 1][index]); // original and its corrections
        for row in rows {
            assert_eq!(row["session_id"], *session);
            assert_eq!(row["budget_id"], budget_id);
            let entries = row["entries"].as_array().unwrap();
            assert_eq!(entries.len(), 2);
            assert!(entries.iter().all(|entry| entry["session_id"] == *session));
        }
        assert_eq!(
            test_amount_units(&ledger["coverage"]["consumed_amount"]),
            9000
        );
        let auth = read(
            &state,
            &format!("/spend/authorizations?session_id={session}"),
        );
        let records = auth["authorization_records"].as_array().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["session_id"], *session);
        let filtered = read(&state, &format!("/ledger/summary?session_id={session}"));
        assert_eq!(
            filtered["totals"][0]["amount"]["display"],
            ["0.007", "0.002"][index]
        );
        assert_eq!(filtered["by_session"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["by_session"][0]["session_id"], *session);
        assert_eq!(filtered["by_session"][0]["chain_count"], 1);
    }
    let merchants = summary["by_billing_merchant"].as_array().unwrap();
    assert_eq!(merchants.len(), 2);
    assert_eq!(merchants[0]["billing_merchant_id"], json!(first_merchant));
    assert_eq!(merchants[0]["amount"]["display"], "0.007");
    assert_eq!(
        merchants[1]["billing_merchant"],
        json!(catalog[1].billing_merchant.display_name)
    );
    assert_eq!(merchants[1]["amount"]["display"], "0.002");
    assert_eq!(summary["by_agent"].as_array().unwrap().len(), 1);
    assert_eq!(summary["by_agent"][0]["agent_id"], json!(agent_id));
    assert_eq!(summary["by_agent"][0]["chain_count"], 2);
    let buckets = summary["daily"]["buckets"].as_array().unwrap();
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0]["date"], summary["daily"]["through"]);
    assert_eq!(buckets[0]["amount"], summary["totals"][0]["amount"]);
    assert_eq!(summary["unpriced_chain_count"], 0);
    // Agent filters narrow every section; the idle agent has spent nothing.
    let filtered = read(&state, &format!("/ledger/summary?agent_id={}", agent_id));
    assert_eq!(filtered["totals"], summary["totals"]);
    let idle_summary = read(
        &state,
        &format!("/ledger/summary?agent_id={}", idle.agent_id),
    );
    assert_eq!(idle_summary["totals"], json!([]));
    assert_eq!(idle_summary["by_agent"], json!([]));
    for bad in [
        "/ledger/summary?days=0",
        "/ledger/summary?days=367",
        "/ledger/summary?budget_id=x",
        "/ledger/summary?limit=5",
    ] {
        assert_ne!(
            route(authenticated_get_request(bad), &state).status,
            200,
            "{bad}"
        );
    }
    // Another owner sees none of it, even with a known public agent id.
    init(
        json!({"username":"bob-summary","display_name":"Bob","email":"bob-summary@example.com"})
            .to_string(),
        &state,
    )
    .unwrap();
    assert_eq!(read(&state, "/ledger/summary")["totals"], json!([]));
    assert_ne!(
        route(
            authenticated_get_request(&format!("/ledger/summary?agent_id={}", agent_id)),
            &state
        )
        .status,
        200
    );
    std::fs::remove_file(path).ok();
}
