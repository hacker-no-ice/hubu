use gongbu_api::{
    application::ArtifactServiceActivities,
    artifact::{ArtifactLimits, ArtifactService, LocalFsStorage},
    execution::{Execution, Repository},
    http::{Api, ArtifactListResponse, AuthenticatedCaller, ExecutionResponse, ExecutionStatus},
    hubu::{HubuClient, ProductionHubuActivities},
    provider::{
        contract::{
            AdapterCapabilities, AdapterOutcome, AsyncProviderOperation, NormalizedRequest,
            NormalizedUsage, PricingCatalog, ProviderAdapter, ProviderFailure,
        },
        registry::{ProviderRegistry, ValidatedProviderCatalog},
        targets::ProviderTargetConfig,
    },
    redaction::Redactor,
    secrets::ProviderSecret,
    temporal::{ExecutionScheduler, ScheduleError},
    workflow::{
        ActivityError, ExecutionWorkflow, HubuActivities, OperatorReconciliationRequest,
        ProviderAccess, ProviderActivities, ProviderArtifact, ProviderSuccess,
    },
};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{
    cell::{Cell, RefCell},
    env,
    fs::{self, File},
    io::Cursor,
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};
use tempfile::{tempdir, TempDir};

const AUTH_TOKEN: &str = "hubu_e2e_local_auth";
const RECONCILIATION_TOKEN: &str = "hubu_reconcile_e2e_local_auth";
const AUTHORIZED_MINOR: i64 = 40;
const ACTUAL_MINOR: i64 = 40;
const NOW: &str = "2026-08-17T00:00:00Z";
const POLICY: &str = r#"id: hubu_gongbu_e2e
version: v1
default_effect: deny
rules:
  - id: allow_gongbu_executor
    effect: allow
    reason: deterministic local Gongbu executor test
    when:
      op: eq
      field: provider
      value:
        string: provider:local:fixture
"#;

#[test]
#[ignore = "run through scripts/integration-hubu-gongbu-executor.sh"]
fn deterministic_hubu_to_gongbu_executor_contract() {
    let mut workspace = TestWorkspace::start();
    let [agent_a, agent_b] = workspace.admin.provision();
    let repository = Repository::open(workspace.root().join("gongbu.sqlite3"), Redactor::default())
        .expect("open isolated Gongbu state");
    let artifact_service = ArtifactService::new(
        repository.clone(),
        LocalFsStorage::new(workspace.root().join("artifacts")),
        ArtifactLimits::default(),
    );
    let artifact_activities =
        ArtifactServiceActivities::new(artifact_service.clone(), || NOW.to_string());
    let admission_api = Api::new_with_authorization_resolver(
        repository.clone(),
        artifact_service,
        admission_catalog(),
        Arc::new(AdmissionScheduler),
        i64::MAX,
        Arc::new(ProductionHubuActivities::new(
            workspace.hubu_client(),
            repository.clone(),
        )),
        || NOW.to_string(),
    );
    let owner = AuthenticatedCaller::service_installation();
    let admission = AdmissionContext {
        api: &admission_api,
        owner: &owner,
        repository: &repository,
    };

    let success_a = run_success(
        &workspace,
        &agent_a,
        &artifact_activities,
        &admission,
        "hub-140:agent-a-success-replay",
        Fault::None,
    );
    assert_eq!(success_a.provider_calls, 1);
    assert_eq!(success_a.hubu_settle_calls, 1);
    assert_eq!(success_a.hubu_release_calls, 0);
    assert_terminal_claim(
        &workspace,
        &agent_a,
        &success_a.claim_id,
        "settled",
        ACTUAL_MINOR,
    );

    let success_b = run_success(
        &workspace,
        &agent_b,
        &artifact_activities,
        &admission,
        "hub-140:agent-b-success-replay",
        Fault::None,
    );
    assert_eq!(success_b.provider_calls, 1);
    assert_eq!(success_b.hubu_settle_calls, 1);
    assert_eq!(success_b.hubu_release_calls, 0);
    assert_terminal_claim(
        &workspace,
        &agent_b,
        &success_b.claim_id,
        "settled",
        ACTUAL_MINOR,
    );

    let failed = run_provider_failure(
        &workspace,
        &agent_a,
        &artifact_activities,
        &admission,
        "hub-83:proven-provider-failure",
    );
    assert_eq!(failed.provider_calls, 1);
    assert_eq!(failed.hubu_settle_calls, 0);
    assert_eq!(failed.hubu_release_calls, 1);
    assert_terminal_claim(
        &workspace,
        &agent_a,
        &failed.claim_id,
        "released",
        ACTUAL_MINOR,
    );

    let ambiguous_claim = run_ambiguous_claim_recovery(
        &workspace,
        &agent_a,
        &artifact_activities,
        &admission,
        "hub-83:ambiguous-claim",
    );
    assert_eq!(ambiguous_claim.provider_calls, 0);
    assert_eq!(ambiguous_claim.hubu_claim_calls, 2);
    assert_eq!(ambiguous_claim.hubu_release_calls, 1);
    assert_terminal_claim(
        &workspace,
        &agent_a,
        &ambiguous_claim.claim_id,
        "released",
        ACTUAL_MINOR,
    );

    let ambiguous_settlement = run_success(
        &workspace,
        &agent_a,
        &artifact_activities,
        &admission,
        "hub-83:ambiguous-settlement",
        Fault::DropSettlementResponse,
    );
    assert_eq!(ambiguous_settlement.provider_calls, 1);
    assert_eq!(ambiguous_settlement.hubu_settle_calls, 2);
    assert_eq!(ambiguous_settlement.hubu_release_calls, 0);
    assert_terminal_claim(
        &workspace,
        &agent_a,
        &ambiguous_settlement.claim_id,
        "settled",
        ACTUAL_MINOR * 2,
    );

    let budget_a = workspace.admin.budget_for(&agent_a.agent_id);
    assert_eq!(
        whole_cent_fixture(&budget_a["consumed_amount"]),
        ACTUAL_MINOR * 2
    );
    assert_eq!(whole_cent_fixture(&budget_a["frozen_amount"]), 0);
    assert_eq!(
        whole_cent_fixture(&budget_a["remaining_amount"]),
        1_000 - ACTUAL_MINOR * 2
    );
    let budget_b = workspace.admin.budget_for(&agent_b.agent_id);
    // Gongbu settles in the same micro-units Hubu charges.
    assert_eq!(
        budget_b["consumed_amount"]["units"],
        success_b.settlement_units.unwrap().to_string()
    );
    assert_eq!(budget_b["consumed_amount"]["scale"], 6);
    assert_eq!(
        whole_cent_fixture(&budget_b["consumed_amount"]),
        ACTUAL_MINOR
    );
    assert_eq!(whole_cent_fixture(&budget_b["frozen_amount"]), 0);
    assert_eq!(
        whole_cent_fixture(&budget_b["remaining_amount"]),
        1_000 - ACTUAL_MINOR
    );

    let concurrent_a = workspace.admin.authorize(&agent_a, "hub-122:concurrent-a");
    let concurrent_b = workspace.admin.authorize(&agent_a, "hub-122:concurrent-b");
    let admitted_a = admit_execution(
        admission.api,
        admission.owner,
        admission.repository,
        "hub-122:concurrent-a",
        &concurrent_a,
    );
    let admitted_b = admit_execution(
        admission.api,
        admission.owner,
        admission.repository,
        "hub-122:concurrent-b",
        &concurrent_b,
    );
    assert_ne!(admitted_a.execution_id, admitted_b.execution_id);
    let budget_a = workspace.admin.budget_for(&agent_a.agent_id);
    assert_eq!(
        whole_cent_fixture(&budget_a["consumed_amount"]),
        ACTUAL_MINOR * 2
    );
    assert_eq!(
        whole_cent_fixture(&budget_a["frozen_amount"]),
        AUTHORIZED_MINOR * 2
    );
    assert_eq!(
        whole_cent_fixture(&budget_a["remaining_amount"]),
        1_000 - ACTUAL_MINOR * 2 - AUTHORIZED_MINOR * 2
    );

    let restarted_repository =
        Repository::open(workspace.root().join("gongbu.sqlite3"), Redactor::default())
            .expect("reopen Gongbu state after simulated process restart");
    let restarted_artifacts = ArtifactService::new(
        restarted_repository.clone(),
        LocalFsStorage::new(workspace.root().join("artifacts")),
        ArtifactLimits::default(),
    );
    let restarted_api = Api::new_with_authorization_resolver(
        restarted_repository.clone(),
        restarted_artifacts,
        admission_catalog(),
        Arc::new(AdmissionScheduler),
        i64::MAX,
        Arc::new(ProductionHubuActivities::new(
            workspace.hubu_client(),
            restarted_repository.clone(),
        )),
        || NOW.to_string(),
    );
    for result in [&success_a, &success_b] {
        let replay = admit_execution_with_token(
            &restarted_api,
            &owner,
            &restarted_repository,
            &result.operation_key,
            &result.spend_auth_token_id,
        );
        assert_eq!(replay.execution_id, result.execution_id);
        assert_eq!(
            assert_known_execution_and_artifact(&restarted_api, &owner, &result.execution_id),
            result.artifact_id
        );
    }

    let log = fs::read_to_string(&workspace.log_path).expect("read Hubu server log");
    for route in [
        "/spend/authorize",
        "/spend/executor/resolve",
        "/spend/executor/validate",
        "/spend/executor/claim",
        "/spend/executor/settle",
        "/spend/executor/release",
    ] {
        assert!(
            log.contains(&format!(r#""path":"{route}""#)),
            "Hubu audit log omitted {route}; state is preserved at {}",
            workspace.root().display()
        );
    }

    recover_submitted_operation(
        &mut workspace,
        &repository,
        &artifact_activities,
        &admitted_a.execution_id,
    );
    workspace.mark_success();
}

/// A durable accepted operation survives rotation, but its grant can never
/// be used to submit again. All provider interactions use in-memory fixtures.
fn recover_submitted_operation(
    workspace: &mut TestWorkspace,
    repository: &Repository,
    artifacts: &ArtifactServiceActivities,
    id: &str,
) {
    let hubu = ProductionHubuActivities::new(workspace.hubu_client(), repository.clone());
    let provider = PollOnly(Cell::new(0));
    let workflow = ExecutionWorkflow {
        repository,
        hubu: &hubu,
        provider: &provider,
        artifacts,
    };
    workflow.preflight_phase(id, NOW).unwrap();
    workflow.claim_phase(id, NOW).unwrap();
    let active = workflow.validate_claim_phase(id, NOW).unwrap();
    assert_eq!(active.status, "executing");
    let submit = || hubu.verify_provider_access(&active, ProviderAccess::Submit);
    let poll = || hubu.verify_provider_access(&active, ProviderAccess::Poll);
    submit().unwrap();
    assert_eq!(
        submit(),
        Err(ActivityError::Proven("authorization_replayed".into()))
    );
    let attempt = repository.get_provider_attempt_for_execution(id).unwrap();
    repository
        .begin_provider_transmission(&attempt.provider_attempt_id, NOW)
        .unwrap();
    assert!(poll().is_err(), "no provider operation checkpoint");
    let operation = AsyncProviderOperation {
        provider_request_id: Some("request-367".into()),
        provider_operation_id: "operation-367".into(),
        polling_host: "fixture.invalid".into(),
        polling_recovery: None,
        deadline_unix_ms: chrono::Utc::now().timestamp_millis() + 120_000,
    };
    repository
        .record_provider_operation(&attempt.provider_attempt_id, &operation, NOW)
        .unwrap();
    poll().unwrap();

    // Even damage to the submitted flag cannot turn an accepted operation
    // back into a new submission in the original run.
    let conn = rusqlite::Connection::open(workspace.root().join("gongbu.sqlite3")).unwrap();
    conn.execute(
        "UPDATE hubu_claim_grants SET submitted=0 WHERE execution_id=?1",
        [id],
    )
    .unwrap();
    assert!(poll().is_err());
    assert_eq!(
        submit(),
        Err(ActivityError::Proven("authorization_replayed".into()))
    );
    conn.execute(
        "UPDATE hubu_claim_grants SET submitted=1 WHERE execution_id=?1",
        [id],
    )
    .unwrap();
    drop(conn);
    workspace.restart();
    assert!(poll().is_err(), "unreachable previous Hubu");
    let db = workspace.root().join("gongbu.sqlite3");
    let reopened = Repository::open(&db, Redactor::default()).unwrap();
    let hubu = ProductionHubuActivities::new(workspace.hubu_client(), reopened.clone());
    let poll = || hubu.verify_provider_access(&active, ProviderAccess::Poll);
    let mismatch = Err(ActivityError::Proven("authorization_mismatch".into()));
    assert_eq!(
        hubu.verify_provider_access(&active, ProviderAccess::Submit),
        Err(ActivityError::Proven(
            "authorization_signature_invalid".into()
        ))
    );
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "UPDATE provider_attempts SET provider_operation_id='changed' WHERE execution_id=?1",
        [id],
    )
    .unwrap();
    assert_eq!(poll(), mismatch);
    conn.execute(
        "UPDATE provider_attempts SET provider_operation_id='operation-367' WHERE execution_id=?1",
        [id],
    )
    .unwrap();
    let original: String = conn
        .query_row(
            "SELECT signed_json FROM hubu_claim_grants WHERE execution_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute("UPDATE hubu_claim_grants SET signed_json=json_set(signed_json, '$.signature', 'changed') WHERE execution_id=?1", [id]).unwrap();
    assert_eq!(poll(), mismatch);
    conn.execute(
        "UPDATE hubu_claim_grants SET signed_json=?1 WHERE execution_id=?2",
        [original.as_str(), id],
    )
    .unwrap();

    let workflow = ExecutionWorkflow {
        repository: &reopened,
        hubu: &hubu,
        provider: &provider,
        artifacts,
    };
    for _ in 0..2 {
        assert_eq!(workflow.run(id, NOW).unwrap().status, "succeeded");
    }
    assert_eq!(provider.0.get(), 1);
    let claim = workspace
        .hubu_client()
        .inspect_claim(active.hubu_claim_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(claim.status, "settled");
    assert!(poll().is_err());
}

struct PollOnly(Cell<usize>);
impl ProviderActivities for PollOnly {
    fn preflight(&self, _: &Execution) -> Result<(), ActivityError> {
        Ok(())
    }
    fn invoke(&self, _: &Execution, _: &str) -> Result<ProviderSuccess, ActivityError> {
        panic!("recovery must never submit")
    }
    fn poll_existing(
        &self,
        execution: &Execution,
        attempt: &str,
        operation: &AsyncProviderOperation,
    ) -> Result<ProviderSuccess, ActivityError> {
        assert_eq!(operation.provider_operation_id, "operation-367");
        self.0.set(self.0.get() + 1);
        let mut result = DeterministicProvider::success().invoke(execution, attempt)?;
        result.request_id = operation.provider_request_id.clone();
        result.operation_id = Some(operation.provider_operation_id.clone());
        Ok(result)
    }
}

#[derive(Clone, Copy)]
enum Fault {
    None,
    DropSettlementResponse,
}

struct ScenarioResult {
    execution_id: String,
    operation_key: String,
    spend_auth_token_id: String,
    artifact_id: String,
    claim_id: String,
    provider_calls: usize,
    hubu_claim_calls: usize,
    hubu_settle_calls: usize,
    hubu_release_calls: usize,
    /// Gongbu's durable settlement, in micro-units, when one was settled.
    settlement_units: Option<i64>,
}

struct AdmissionContext<'a> {
    api: &'a Api,
    owner: &'a AuthenticatedCaller,
    repository: &'a Repository,
}

fn run_success(
    workspace: &TestWorkspace,
    provisioned: &Provisioned,
    artifacts: &ArtifactServiceActivities,
    admission: &AdmissionContext<'_>,
    operation_key: &str,
    fault: Fault,
) -> ScenarioResult {
    let authorization = workspace.admin.authorize(provisioned, operation_key);
    let execution = concurrently_admit_execution(
        admission.api,
        admission.owner,
        admission.repository,
        operation_key,
        &authorization,
    );

    let provider = DeterministicProvider::success();
    let hubu = FaultingProductionHubu::new(
        workspace.hubu_client(),
        admission.repository.clone(),
        matches!(fault, Fault::DropSettlementResponse),
        false,
    );
    let workflow = ExecutionWorkflow {
        repository: admission.repository,
        hubu: &hubu,
        provider: &provider,
        artifacts,
    };
    let first = workflow
        .run(&execution.execution_id, NOW)
        .expect("run execution");
    let completed = if matches!(fault, Fault::DropSettlementResponse) {
        assert_eq!(first.status, "reconciliation_required");
        assert_eq!(provider.calls.get(), 1);
        let claim_id = first.hubu_claim_id.as_deref().expect("persisted claim");
        let already_settled = workspace.hubu_client().inspect_claim(claim_id).unwrap();
        assert_eq!(already_settled.status, "settled");
        workflow
            .recover(&execution.execution_id, NOW, None)
            .expect("recover identical settlement")
    } else {
        first
    };
    assert_eq!(completed.status, "succeeded");
    let snapshot = admission
        .repository
        .get_hubu_authorization_snapshot(&execution.execution_id)
        .expect("load authoritative Hubu principal snapshot");
    assert_eq!(snapshot.agent_id, provisioned.agent_id);
    assert_eq!(snapshot.account_id, provisioned.account_id);

    let terminal_replay = workflow
        .run(&execution.execution_id, NOW)
        .expect("terminal replay");
    assert_eq!(terminal_replay.execution_id, execution.execution_id);
    assert_eq!(terminal_replay.status, "succeeded");
    assert_eq!(
        provider.calls.get(),
        1,
        "provider must execute exactly once"
    );
    assert_eq!(
        admission
            .repository
            .count_artifacts_for_execution(&execution.execution_id)
            .unwrap(),
        1
    );
    assert_eq!(
        admission
            .repository
            .get_provider_attempt_for_execution(&execution.execution_id)
            .unwrap()
            .outcome,
        "succeeded"
    );
    let receipt = admission
        .repository
        .get_receipt_for_execution(&execution.execution_id)
        .expect("durable Gongbu receipt");
    assert_eq!(receipt.settlement_units, ACTUAL_MINOR * 10_000);
    assert!(receipt.settled_at.is_some());
    let claim_id = completed.hubu_claim_id.expect("persisted Hubu claim");
    assert_eq!(
        receipt.hubu_settlement_id.as_deref(),
        workspace
            .hubu_client()
            .inspect_claim(&claim_id)
            .unwrap()
            .settlement_id
            .as_deref()
    );
    let artifact_id = assert_known_execution_and_artifact(
        admission.api,
        admission.owner,
        &execution.execution_id,
    );

    ScenarioResult {
        settlement_units: Some(receipt.settlement_units),
        execution_id: execution.execution_id,
        operation_key: operation_key.to_string(),
        spend_auth_token_id: string_at(&authorization, "auth_token_id"),
        artifact_id,
        claim_id,
        provider_calls: provider.calls.get(),
        hubu_claim_calls: hubu.claim_calls.get(),
        hubu_settle_calls: hubu.settle_calls.get(),
        hubu_release_calls: hubu.release_calls.get(),
    }
}

fn run_provider_failure(
    workspace: &TestWorkspace,
    provisioned: &Provisioned,
    artifacts: &ArtifactServiceActivities,
    admission: &AdmissionContext<'_>,
    operation_key: &str,
) -> ScenarioResult {
    let authorization = workspace.admin.authorize(provisioned, operation_key);
    let execution = admit_execution(
        admission.api,
        admission.owner,
        admission.repository,
        operation_key,
        &authorization,
    );
    let provider = DeterministicProvider::proven_failure();
    let hubu = FaultingProductionHubu::new(
        workspace.hubu_client(),
        admission.repository.clone(),
        false,
        false,
    );
    let workflow = ExecutionWorkflow {
        repository: admission.repository,
        hubu: &hubu,
        provider: &provider,
        artifacts,
    };
    let done = workflow.run(&execution.execution_id, NOW).unwrap();
    assert_eq!(done.status, "released");
    workflow.run(&execution.execution_id, NOW).unwrap();
    assert_eq!(provider.calls.get(), 1);
    assert_eq!(
        admission
            .repository
            .get_provider_attempt_for_execution(&execution.execution_id)
            .unwrap()
            .outcome,
        "failed"
    );
    assert_eq!(
        admission
            .repository
            .count_artifacts_for_execution(&execution.execution_id)
            .unwrap(),
        0
    );
    assert!(admission
        .repository
        .get_receipt_for_execution(&execution.execution_id)
        .is_err());

    ScenarioResult {
        settlement_units: None,
        execution_id: execution.execution_id,
        operation_key: operation_key.to_string(),
        spend_auth_token_id: string_at(&authorization, "auth_token_id"),
        artifact_id: String::new(),
        claim_id: done.hubu_claim_id.expect("persisted Hubu claim"),
        provider_calls: provider.calls.get(),
        hubu_claim_calls: hubu.claim_calls.get(),
        hubu_settle_calls: hubu.settle_calls.get(),
        hubu_release_calls: hubu.release_calls.get(),
    }
}

fn run_ambiguous_claim_recovery(
    workspace: &TestWorkspace,
    provisioned: &Provisioned,
    artifacts: &ArtifactServiceActivities,
    admission: &AdmissionContext<'_>,
    operation_key: &str,
) -> ScenarioResult {
    let authorization = workspace.admin.authorize(provisioned, operation_key);
    let execution = admit_execution(
        admission.api,
        admission.owner,
        admission.repository,
        operation_key,
        &authorization,
    );
    let provider = DeterministicProvider::success();
    let hubu = FaultingProductionHubu::new(
        workspace.hubu_client(),
        admission.repository.clone(),
        false,
        true,
    );
    let workflow = ExecutionWorkflow {
        repository: admission.repository,
        hubu: &hubu,
        provider: &provider,
        artifacts,
    };
    let held = workflow.run(&execution.execution_id, NOW).unwrap();
    assert_eq!(held.status, "reconciliation_required");
    assert!(held.hubu_claim_id.is_none());
    assert_eq!(provider.calls.get(), 0);
    let first_claim_id = hubu
        .first_claim_id
        .borrow()
        .clone()
        .expect("server accepted the first claim");

    let recovered = workflow
        .recover(&execution.execution_id, NOW, None)
        .expect("recover claim by immutable operation identity");
    assert_eq!(recovered.status, "released");
    assert_eq!(
        recovered.hubu_claim_id.as_deref(),
        Some(first_claim_id.as_str())
    );
    workflow.run(&execution.execution_id, NOW).unwrap();
    assert_eq!(
        provider.calls.get(),
        0,
        "claim recovery must not invoke provider"
    );

    ScenarioResult {
        settlement_units: None,
        execution_id: execution.execution_id,
        operation_key: operation_key.to_string(),
        spend_auth_token_id: string_at(&authorization, "auth_token_id"),
        artifact_id: String::new(),
        claim_id: first_claim_id,
        provider_calls: provider.calls.get(),
        hubu_claim_calls: hubu.claim_calls.get(),
        hubu_settle_calls: hubu.settle_calls.get(),
        hubu_release_calls: hubu.release_calls.get(),
    }
}

fn admit_execution(
    api: &Api,
    owner: &AuthenticatedCaller,
    repository: &Repository,
    operation_key: &str,
    authorization: &Value,
) -> Execution {
    admit_execution_with_token(
        api,
        owner,
        repository,
        operation_key,
        &string_at(authorization, "auth_token_id"),
    )
}

fn admit_execution_with_token(
    api: &Api,
    owner: &AuthenticatedCaller,
    repository: &Repository,
    operation_key: &str,
    spend_auth_token_id: &str,
) -> Execution {
    let body = serde_json::to_vec(&json!({
        "schema_version": 2,
        "spend_auth_token_id": spend_auth_token_id,
        "input": {"prompt":"deterministic blue pixel","image_count":1},
        "input_schema_version": 1,
        "target_id": "gongbu:target:v1:af27a84c94f48f000bcb64cb0f432e2770aaca7e1293be76b29a8dc6185be0f8"
    }))
    .unwrap();
    let response = api.handle("POST", "/v2/executions", Some(owner), &body);
    assert_eq!(
        response.status,
        200,
        "Gongbu rejected {operation_key}: {}",
        String::from_utf8_lossy(&response.body)
    );
    let admitted: ExecutionResponse = serde_json::from_slice(&response.body).unwrap();
    repository
        .get_execution(&admitted.execution_id)
        .expect("load admitted Gongbu execution")
}

fn concurrently_admit_execution(
    api: &Api,
    owner: &AuthenticatedCaller,
    repository: &Repository,
    operation_key: &str,
    authorization: &Value,
) -> Execution {
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = [api.clone(), api.clone()]
        .into_iter()
        .map(|api| {
            let barrier = barrier.clone();
            let owner = *owner;
            let repository = repository.clone();
            let operation_key = operation_key.to_string();
            let authorization = authorization.clone();
            thread::spawn(move || {
                barrier.wait();
                admit_execution(&api, &owner, &repository, &operation_key, &authorization)
            })
        })
        .collect();
    let admitted: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("duplicate admission thread"))
        .collect();
    assert_eq!(admitted[0].execution_id, admitted[1].execution_id);
    admitted.into_iter().next().unwrap()
}

fn assert_known_execution_and_artifact(
    api: &Api,
    caller: &AuthenticatedCaller,
    execution_id: &str,
) -> String {
    let execution = api.handle(
        "GET",
        &format!("/v1/executions/{execution_id}"),
        Some(caller),
        &[],
    );
    assert_eq!(execution.status, 200);
    let execution: ExecutionResponse = serde_json::from_slice(&execution.body).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Succeeded);

    let listed = api.handle(
        "GET",
        &format!("/v1/executions/{execution_id}/artifacts"),
        Some(caller),
        &[],
    );
    assert_eq!(listed.status, 200);
    let listed: ArtifactListResponse = serde_json::from_slice(&listed.body).unwrap();
    assert_eq!(listed.artifacts.len(), 1);
    let artifact = &listed.artifacts[0];
    let downloaded = api.handle(
        "GET",
        &format!("/v1/artifacts/{}", artifact.artifact_id),
        Some(caller),
        &[],
    );
    assert_eq!(downloaded.status, 200);
    assert_eq!(downloaded.content_type, "image/png");
    assert_eq!(downloaded.body.len() as i64, artifact.size_bytes);
    artifact.artifact_id.clone()
}

fn admission_catalog() -> ValidatedProviderCatalog {
    let targets: ProviderTargetConfig = serde_json::from_value(json!({
        "provider_configs": [{
            "provider_config_version": "mock-pcv-1",
            "workload_type": "image_generation",
            "provider": "mock",
            "adapter": "deterministic",
            "model": "pixel-v1",
            "secret_service": "gongbu.mock",
            "secret_account": "local"
        }]
    }))
    .unwrap();
    let pricing = PricingCatalog::from_json(
        br#"{"schema_version":2,"catalog_version":"hub-83-e2e-v2","rules":[{"rule_id":"one-image","provider":"mock","model":"pixel-v1","currency":"USD","components":[{"unit":"image","rate_numerator_minor":40,"rate_denominator":1}]}]}"#,
    )
    .unwrap();
    let mut registry = ProviderRegistry::new();
    registry.register("mock", "deterministic", |_| Ok(Arc::new(AdmissionAdapter)));
    ValidatedProviderCatalog::bind(targets, pricing, &registry).unwrap()
}

struct AdmissionAdapter;

impl ProviderAdapter for AdmissionAdapter {
    fn adapter_id(&self) -> &str {
        "deterministic"
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            vendor_enforced_idempotency: false,
        }
    }

    fn invoke(
        &self,
        _: &NormalizedRequest,
        _: &Value,
        _: &ProviderSecret,
        _: Option<&str>,
    ) -> Result<AdapterOutcome, ProviderFailure> {
        unreachable!("HTTP admission does not invoke providers")
    }
}

struct AdmissionScheduler;

impl ExecutionScheduler for AdmissionScheduler {
    fn schedule(&self, _: &str) -> Result<(), ScheduleError> {
        Ok(())
    }

    fn reconcile(&self, _: &str, _: OperatorReconciliationRequest) -> Result<(), ScheduleError> {
        Ok(())
    }
}

struct DeterministicProvider {
    calls: Cell<usize>,
    failure: bool,
}

impl DeterministicProvider {
    fn success() -> Self {
        Self {
            calls: Cell::new(0),
            failure: false,
        }
    }

    fn proven_failure() -> Self {
        Self {
            calls: Cell::new(0),
            failure: true,
        }
    }
}

impl ProviderActivities for DeterministicProvider {
    fn preflight(&self, _: &Execution) -> Result<(), ActivityError> {
        Ok(())
    }

    fn invoke(&self, execution: &Execution, _: &str) -> Result<ProviderSuccess, ActivityError> {
        assert!(
            execution.hubu_claim_id.is_some(),
            "Hubu claim must be durable before provider execution"
        );
        self.calls.set(self.calls.get() + 1);
        if self.failure {
            return Err(ActivityError::ProvenWithEvidence {
                submission_diagnostic: None,
                code: "mock_provider_rejected".into(),
                request_id: Some(format!("mock-rejected:{}", execution.operation_key)),
                operation_id: None,
            });
        }
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([0, 96, 255, 255]),
        ))
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("encode deterministic PNG fixture");
        Ok(ProviderSuccess {
            billing_failure: None,
            request_id: Some(format!("mock-request:{}", execution.operation_key)),
            operation_id: Some(format!("mock-operation:{}", execution.operation_key)),
            usage: NormalizedUsage {
                images: Some(1),
                ..Default::default()
            },
            actual_vendor_cost: Some(
                gongbu_api::provider_contract::ActualVendorCost::new(ACTUAL_MINOR, 2, "USD")
                    .unwrap(),
            ),
            artifacts: vec![ProviderArtifact {
                media_type: "image/png".into(),
                bytes: png,
            }],
        })
    }
}

struct FaultingProductionHubu {
    inner: ProductionHubuActivities,
    drop_settlement_response: Cell<bool>,
    drop_claim_response: Cell<bool>,
    first_claim_id: RefCell<Option<String>>,
    claim_calls: Cell<usize>,
    settle_calls: Cell<usize>,
    release_calls: Cell<usize>,
}

impl FaultingProductionHubu {
    fn new(
        client: HubuClient,
        repository: Repository,
        drop_settlement: bool,
        drop_claim: bool,
    ) -> Self {
        Self {
            inner: ProductionHubuActivities::new(client, repository),
            drop_settlement_response: Cell::new(drop_settlement),
            drop_claim_response: Cell::new(drop_claim),
            first_claim_id: RefCell::new(None),
            claim_calls: Cell::new(0),
            settle_calls: Cell::new(0),
            release_calls: Cell::new(0),
        }
    }
}

impl HubuActivities for FaultingProductionHubu {
    fn verify_provider_access(
        &self,
        execution: &Execution,
        access: gongbu_api::workflow::ProviderAccess,
    ) -> Result<(), ActivityError> {
        self.inner.verify_provider_access(execution, access)
    }

    fn preflight(&self, execution: &Execution) -> Result<(), ActivityError> {
        self.inner.preflight(execution)
    }

    fn claim(&self, execution: &Execution) -> Result<String, ActivityError> {
        self.claim_calls.set(self.claim_calls.get() + 1);
        let claim_id = self.inner.claim(execution)?;
        self.first_claim_id
            .borrow_mut()
            .get_or_insert_with(|| claim_id.clone());
        if self.drop_claim_response.replace(false) {
            Err(ActivityError::Ambiguous(
                "simulated_lost_claim_response".into(),
            ))
        } else {
            Ok(claim_id)
        }
    }

    fn validate_claim(&self, execution: &Execution) -> Result<(), ActivityError> {
        self.inner.validate_claim(execution)
    }

    fn settle(
        &self,
        execution: &Execution,
        receipt_id: &str,
        amount_minor: i64,
    ) -> Result<String, ActivityError> {
        self.settle_calls.set(self.settle_calls.get() + 1);
        let settlement_id = self.inner.settle(execution, receipt_id, amount_minor)?;
        if self.drop_settlement_response.replace(false) {
            Err(ActivityError::Ambiguous(
                "simulated_lost_settlement_response".into(),
            ))
        } else {
            Ok(settlement_id)
        }
    }

    fn release(&self, execution: &Execution) -> Result<(), ActivityError> {
        self.release_calls.set(self.release_calls.get() + 1);
        self.inner.release(execution)
    }
}

struct Provisioned {
    agent_id: String,
    account_id: String,
    bearer: String,
    session: String,
}

struct HubuAdmin {
    base_url: String,
    client: Client,
}

impl HubuAdmin {
    fn provision(&self) -> [Provisioned; 2] {
        let user = self.post(
            "/init",
            json!({
                "username":"hub-140-e2e",
                "display_name":"HUB-140 E2E",
                "email":"hub-140@example.invalid"
            }),
        );
        assert!(string_at(&user, "user_id").starts_with("usr_"));
        let provisioned = [
            self.register_agent("hub-140-agent-a", "a"),
            self.register_agent("hub-140-agent-b", "b"),
        ];
        self.post("/policies", json!({"policy_yaml":POLICY}));
        for agent in &provisioned {
            self.post(
                "/budgets",
                json!({
                    "agent_id":agent.agent_id,
                    "amount":"10.00",
                    "ending_before":"2999-01-01T00:00:00Z"
                }),
            );
        }
        provisioned
    }

    fn register_agent(&self, name: &str, seed: &str) -> Provisioned {
        use sha2::{Digest, Sha256};
        let credential_id = seed.repeat(26);
        let secret = seed.repeat(52);
        let bearer = format!("hubu_agent_{credential_id}_{secret}");
        let registration = self.post("/agents/register", json!({"name":name,"version":"HUB-140",
            "agent_credential":{"credential_id":credential_id,"verification_hash":format!("sha256:{:x}", Sha256::digest(secret.as_bytes()))}}));
        self.post(
            "/agents/confirm",
            json!({"agent_ids":[registration["agent_id"]]}),
        );
        let session = self.response(
            self.client
                .post(format!("{}/agents/sessions", self.base_url))
                .bearer_auth(&bearer)
                .json(&json!({"client_name":"e2e","client_version":"1"}))
                .send()
                .unwrap(),
        );
        Provisioned {
            agent_id: string_at(&registration, "agent_id"),
            account_id: string_at(&registration, "account_id"),
            session: string_at(&session, "session_id"),
            bearer,
        }
    }

    fn budget_for(&self, agent_id: &str) -> Value {
        self.get("/budgets")["budgets"]
            .as_array()
            .expect("budget list")
            .iter()
            .find(|budget| budget["agent_id"] == agent_id)
            .unwrap_or_else(|| panic!("missing budget for {agent_id}"))
            .clone()
    }

    fn authorize(&self, provisioned: &Provisioned, operation_key: &str) -> Value {
        let task_id = format!("e2e-task:{operation_key}");
        let response = self.response(
            self.client
                .post(format!("{}/spend/authorize", self.base_url))
                .bearer_auth(&provisioned.bearer)
                .header("Hubu-Session", &provisioned.session)
                .json(&json!({
                    "operation_key":operation_key,
                    "account_id":provisioned.account_id,
                    "amount":format!("{}.{:02}",AUTHORIZED_MINOR/100,AUTHORIZED_MINOR%100),
                    "task_id":task_id,
                    "reason":"Deterministic Gongbu executor test",
                    "lease_profile":"default",
                    "execution_scope": {
                        "schema_version":1,
                        "provider":"provider:local:fixture",
                        "executor":"executor:gongbu:image",
                        "capability":"capability:image:generate",
                        "billing_merchant":"merchant:local"
                    }
                }))
                .send()
                .unwrap(),
        );
        assert_eq!(response["decision"], "allow");
        assert_eq!(response["task_id"], task_id);
        assert_eq!(response["reason"], "Deterministic Gongbu executor test");
        assert_eq!(response["payment"], Value::Null);
        assert_eq!(response["budget_hold"]["status"], "frozen");
        response
    }

    fn get(&self, path: &str) -> Value {
        self.response(
            self.client
                .get(format!("{}{path}", self.base_url))
                .bearer_auth(AUTH_TOKEN)
                .send()
                .expect("send Hubu GET"),
        )
    }

    fn post(&self, path: &str, body: Value) -> Value {
        self.response(
            self.client
                .post(format!("{}{path}", self.base_url))
                .bearer_auth(AUTH_TOKEN)
                .json(&body)
                .send()
                .expect("send Hubu POST"),
        )
    }

    fn response(&self, response: reqwest::blocking::Response) -> Value {
        let status = response.status();
        let body = response.text().expect("read Hubu response");
        assert!(status.is_success(), "Hubu returned {status}: {body}");
        serde_json::from_str(&body).expect("parse Hubu response")
    }
}

struct TestWorkspace {
    executor: HubuClient,
    directory: Option<TempDir>,
    server: Child,
    address: SocketAddr,
    admin: HubuAdmin,
    log_path: PathBuf,
    success: bool,
}

impl TestWorkspace {
    fn start() -> Self {
        Self::start_in(tempdir().expect("create E2E state directory"))
    }

    fn restart(&mut self) {
        self.server.kill().unwrap();
        self.server.wait().unwrap();
        *self = Self::start_in(self.directory.take().unwrap());
    }

    fn start_in(directory: TempDir) -> Self {
        let address = reserve_address();
        let base_url = format!("http://{address}");
        let log_path = directory.path().join("hubu-server.jsonl");
        let lease_config = directory.path().join("lease-config.yaml");
        // Share the executor-neutral conformance corpus's Hubu server profile
        // so Gongbu is qualified against the same lease configuration.
        let corpus: Value = serde_json::from_str(include_str!(
            "../../../fixtures/hubu-executor-conformance-v5.json"
        ))
        .expect("parse Hubu executor conformance corpus");
        fs::write(
            &lease_config,
            corpus["server_profile"]["lease_config_yaml"]
                .as_str()
                .expect("corpus lease configuration"),
        )
        .expect("write lease config");
        let log = File::create(&log_path).expect("create Hubu log");
        let server_bin = env::var_os("HUBU_SERVER_BIN")
            .map(PathBuf::from)
            .expect("HUBU_SERVER_BIN is set by the E2E runner");
        let mut server = Command::new(server_bin)
            .arg(address.to_string())
            .env("HUBU_DB_PATH", directory.path().join("hubu.sqlite3"))
            .env("HUBU_AUTH_TOKEN", AUTH_TOKEN)
            .env_remove("HUBU_AGENT_TOKEN")
            .env_remove("HUBU_AGENT_TOKEN_FILE")
            .current_dir(directory.path())
            .env("HUBU_RECONCILIATION_TOKEN", RECONCILIATION_TOKEN)
            .env("HUBU_LEASE_CONFIG", &lease_config)
            // Owner actions need owner presence (v0.3.0); never raise the
            // real Touch ID dialog from a test server.
            .env("HUBU_OWNER_PRESENCE_PROVIDER", "fixture")
            .stdin(Stdio::piped())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("start real local hubu-server");
        let (hubu, gongbu) = stack_bootstrap::generate().unwrap();
        hubu.write(server.stdin.take().unwrap()).unwrap();
        let executor = HubuClient::new(&base_url).with_bootstrap(gongbu);
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        for _ in 0..100 {
            if client
                .get(format!("{base_url}/health"))
                .send()
                .is_ok_and(|response| response.status().is_success())
            {
                return Self {
                    executor,
                    directory: Some(directory),
                    server,
                    address,
                    admin: HubuAdmin { base_url, client },
                    log_path,
                    success: false,
                };
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = server.kill();
        let _ = server.wait();
        panic!(
            "hubu-server did not become ready; diagnostic state: {}",
            directory.path().display()
        );
    }

    fn root(&self) -> &Path {
        self.directory.as_ref().unwrap().path()
    }

    fn hubu_client(&self) -> HubuClient {
        self.executor.clone()
    }

    fn mark_success(&mut self) {
        self.success = true;
    }
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        if !self.success || thread::panicking() {
            if let Some(directory) = self.directory.take() {
                let path = directory.keep();
                eprintln!(
                    "HUB-83 E2E diagnostic state preserved at {} (Hubu address was {})",
                    path.display(),
                    self.address
                );
            }
        }
    }
}

fn reserve_address() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("reserve loopback port");
    listener.local_addr().unwrap()
}

fn assert_terminal_claim(
    workspace: &TestWorkspace,
    provisioned: &Provisioned,
    claim_id: &str,
    status: &str,
    expected_total_consumed: i64,
) {
    let claim = workspace
        .hubu_client()
        .inspect_claim(claim_id)
        .expect("inspect Hubu claim over HTTP");
    assert_eq!(claim.status, status);
    assert_eq!(claim.spend.agent_id, provisioned.agent_id);
    assert_eq!(claim.spend.account_id, provisioned.account_id);
    assert!(claim.finalized_at.is_some());
    assert!(!claim.reconciliation_required);
    assert_eq!(claim.spend.budget_hold.status, status);
    assert_eq!(
        claim
            .spend
            .budget_hold
            .frozen_amount
            .units
            .parse::<i64>()
            .unwrap(),
        0
    );
    assert_eq!(
        claim
            .spend
            .budget_hold
            .consumed_amount
            .units
            .parse::<i64>()
            .unwrap(),
        expected_total_consumed * 10000
    );
}

fn string_at(value: &Value, field: &str) -> String {
    value[field]
        .as_str()
        .unwrap_or_else(|| panic!("missing string field {field}: {value}"))
        .to_string()
}

fn whole_cent_fixture(value: &Value) -> i64 {
    let units = value["units"].as_str().unwrap().parse::<i64>().unwrap();
    assert_eq!(units % 10000, 0);
    units / 10000
}
