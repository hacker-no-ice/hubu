#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FLOW_ADDR="${HUBU_CORE_FLOW_ADDR:-127.0.0.1:8788}"
FLOW_URL="http://${FLOW_ADDR}"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/hubu-core-flow.XXXXXX")"
SERVER_LOG="${WORK_DIR}/hubu-server.log"
DB_PATH="${WORK_DIR}/hubu.sqlite3"
POLICY_FILE="${WORK_DIR}/policy.yaml"
SERVER_PID=""

cleanup() {
  stop_server
  rm -rf -- "${WORK_DIR}"
}

stop_server() {
  if [[ -n "${SERVER_PID}" ]] && kill -0 "${SERVER_PID}" >/dev/null 2>&1; then
    kill "${SERVER_PID}" >/dev/null 2>&1 || true
    wait "${SERVER_PID}" >/dev/null 2>&1 || true
  fi
  SERVER_PID=""
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Use fresh credentials even when the caller has a local stack configured.
unset HUBU_AUTH_TOKEN HUBU_AGENT_TOKEN HUBU_APPROVAL_TOKEN HUBU_RECONCILIATION_TOKEN
unset HUBU_APPROVAL_TOKEN_FILE HUBU_RECONCILIATION_TOKEN_FILE
export HUBU_AUTH_TOKEN_FILE="${WORK_DIR}/hubu.auth-token"
unset HUBU_AGENT_TOKEN_FILE
export HUBU_AGENT_CREDENTIAL_FILE="${WORK_DIR}/core-flow-agent.token"
export HUBU_AUTH_TOKEN_FILE_GENERATED=1

# Owner actions in this flow use the scripted test provider.
export HUBU_OWNER_PRESENCE_PROVIDER=fixture

fail() {
  printf 'integration-core-flow failed: %s\n' "$*" >&2
  if [[ -s "${SERVER_LOG}" ]]; then
    printf '\nserver log:\n' >&2
    sed 's/^/  /' "${SERVER_LOG}" >&2 || true
  fi
  exit 1
}

assert_contains() {
  local label="$1"
  local haystack="$2"
  local needle="$3"

  if [[ "${haystack}" != *"${needle}"* ]]; then
    printf 'expected %s to contain: %s\n' "${label}" "${needle}" >&2
    printf '\n%s output:\n%s\n' "${label}" "${haystack}" >&2
    fail "missing expected output"
  fi
}

assert_not_contains() {
  local label="$1"
  local haystack="$2"
  local needle="$3"

  if [[ "${haystack}" == *"${needle}"* ]]; then
    printf 'expected %s not to contain: %s\n' "${label}" "${needle}" >&2
    printf '\n%s output:\n%s\n' "${label}" "${haystack}" >&2
    fail "unexpected output"
  fi
}

extract_field() {
  local output="$1"
  local field="$2"

  awk -F': ' -v field="${field}" '$1 == "  " field { print $2; exit }' <<< "${output}"
}

hubu() {
  "${ROOT_DIR}/target/debug/hubu" --url "${FLOW_URL}" "$@"
}

wait_for_server() {
  for _ in $(seq 1 100); do
    if [[ -n "${SERVER_PID}" ]] && ! kill -0 "${SERVER_PID}" >/dev/null 2>&1; then
      fail "server exited before becoming ready"
    fi
    if hubu health >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done

  fail "server did not become ready"
}

cd "${ROOT_DIR}"

cargo build --locked --bin hubu-server --bin hubu

start_server() {
  HUBU_OWNER_PRESENCE_FIXTURE="$1" HUBU_DB_PATH="${DB_PATH}" \
    python3 "${ROOT_DIR}/scripts/fixture_bootstrap.py" "${ROOT_DIR}/target/debug/hubu-server" "${FLOW_ADDR}" >>"${SERVER_LOG}" 2>&1 &
  SERVER_PID="$!"
  wait_for_server
}

start_server confirm

HUMAN_OUTPUT="$(hubu register human --username alice-example --display-name "Alice Example" --email alice@example.com)"
assert_contains "human registration" "${HUMAN_OUTPUT}" "Human registered"
assert_contains "human registration" "${HUMAN_OUTPUT}" "username: alice-example"
assert_contains "human registration" "${HUMAN_OUTPUT}" "display_name: Alice Example"
USER_ID="$(extract_field "${HUMAN_OUTPUT}" "user_id")"
[[ -n "${USER_ID}" ]] || fail "could not parse user_id"

USER_LIST_OUTPUT="$(hubu user list)"
assert_contains "user list" "${USER_LIST_OUTPUT}" "CURRENT"
assert_contains "user list" "${USER_LIST_OUTPUT}" "${USER_ID}"
assert_contains "user list" "${USER_LIST_OUTPUT}" "alice-example"
assert_contains "user list" "${USER_LIST_OUTPUT}" "*"

GUIDANCE_OUTPUT="$(hubu protocol agent-registration)"
assert_contains "registration guidance" "${GUIDANCE_OUTPUT}" '"protocol_version": "hubu-agent-registration-v1"'
assert_contains "registration guidance" "${GUIDANCE_OUTPUT}" '"canonicalization": "canonical_json_v1"'
assert_contains "registration guidance" "${GUIDANCE_OUTPUT}" '"agent_name"'
assert_contains "registration guidance" "${GUIDANCE_OUTPUT}" '"identity_fingerprint"'

DRY_RUN_OUTPUT="$(hubu register agent --name core-flow-agent --version ci --dry-run)"
assert_contains "agent dry-run envelope" "${DRY_RUN_OUTPUT}" '"agent_name": "core-flow-agent"'
assert_contains "agent dry-run envelope" "${DRY_RUN_OUTPUT}" '"owner"'
assert_contains "agent dry-run envelope" "${DRY_RUN_OUTPUT}" '"pub_id": "'"${USER_ID}"'"'
assert_contains "agent dry-run envelope" "${DRY_RUN_OUTPUT}" '"fingerprint": "sha256:'

AGENT_OUTPUT="$(hubu register agent --name core-flow-agent --version ci)"
assert_contains "agent registration" "${AGENT_OUTPUT}" "Registration review"
assert_contains "agent registration" "${AGENT_OUTPUT}" "Agent registered"
AGENT_ID="$(extract_field "${AGENT_OUTPUT}" "agent_id")"
[[ -n "${AGENT_ID}" ]] || fail "could not parse agent_id"
ACCOUNT_ID="$(extract_field "${AGENT_OUTPUT}" "account_id")"
[[ -n "${ACCOUNT_ID}" ]] || fail "could not parse account_id"

REPEAT_AGENT_OUTPUT="$(hubu register agent --name core-flow-agent --version ci)"
assert_contains "repeat agent registration" "${REPEAT_AGENT_OUTPUT}" "Agent already registered; reused existing records"
[[ "$(extract_field "${REPEAT_AGENT_OUTPUT}" "agent_id")" == "${AGENT_ID}" ]] || fail "repeat registration returned a different agent_id"
[[ "$(extract_field "${REPEAT_AGENT_OUTPUT}" "account_id")" == "${ACCOUNT_ID}" ]] || fail "repeat registration returned a different account_id"

python3 "${ROOT_DIR}/scripts/fixture_agent.py" "${FLOW_URL}" "${HUBU_AUTH_TOKEN_FILE}"   "${HUBU_AGENT_CREDENTIAL_FILE}" <<<"${DRY_RUN_OUTPUT}"

hubu policy new-template --path "${POLICY_FILE}" >/dev/null
POLICY_VALIDATE_OUTPUT="$(hubu policy validate --path "${POLICY_FILE}")"
assert_contains "policy validate" "${POLICY_VALIDATE_OUTPUT}" "Policy valid"
POLICY_OUTPUT="$(hubu policy add --path "${POLICY_FILE}")"
assert_contains "policy add" "${POLICY_OUTPUT}" "Policy added"
assert_contains "policy add preview" "${POLICY_OUTPUT}" "No policy applies to the owner default"
assert_contains "policy add preview" "${POLICY_OUTPUT}" "+ id: starter_spending_policy"
assert_contains "policy add" "${POLICY_OUTPUT}" "scope: user_default"
assert_contains "policy add" "${POLICY_OUTPUT}" "default_decision: needs_approval"
POLICY_LIST_OUTPUT="$(hubu policy list)"
assert_contains "policy list" "${POLICY_LIST_OUTPUT}" "SCOPE"
assert_contains "policy list" "${POLICY_LIST_OUTPUT}" "user_default"
assert_contains "policy list" "${POLICY_LIST_OUTPUT}" "starter_spending_policy"
sed -i.bak 's/^version: starter-1$/version: starter-2/' "${POLICY_FILE}" && rm -f "${POLICY_FILE}.bak"
POLICY_APPLY_OUTPUT="$(hubu policy apply --path "${POLICY_FILE}")"
assert_contains "policy apply preview" "${POLICY_APPLY_OUTPUT}" "Changes to the policy for the owner default"
assert_contains "policy apply preview" "${POLICY_APPLY_OUTPUT}" "- version: starter-1"
assert_contains "policy apply preview" "${POLICY_APPLY_OUTPUT}" "+ version: starter-2"
assert_contains "policy apply" "${POLICY_APPLY_OUTPUT}" "Policy applied"
INVALID_POLICY_FILE="$(mktemp -t hubu-core-flow-invalid-policy.XXXXXX.yaml)"
printf 'id: broken\nversion: 1\ndefault_effect: maybe\nrules: []\n' > "${INVALID_POLICY_FILE}"
if INVALID_POLICY_OUTPUT="$(hubu policy apply --path "${INVALID_POLICY_FILE}" 2>&1)"; then
  fail "policy apply accepted an invalid file"
fi
rm -f "${INVALID_POLICY_FILE}"
assert_contains "invalid policy apply" "${INVALID_POLICY_OUTPUT}" "line"
assert_not_contains "invalid policy apply" "${INVALID_POLICY_OUTPUT}" "Changes to the policy"

AGENTS_OUTPUT="$(hubu agent list)"
assert_contains "agent list" "${AGENTS_OUTPUT}" "${AGENT_ID}"
assert_contains "agent list" "${AGENTS_OUTPUT}" "core-flow-agent"
assert_contains "agent list" "${AGENTS_OUTPUT}" "${USER_ID}"
assert_contains "agent list" "${AGENTS_OUTPUT}" "alice-example"
assert_contains "agent list" "${AGENTS_OUTPUT}" "active"
ALL_AGENTS_OUTPUT="$(hubu agent list --all)"
assert_contains "agent list all" "${ALL_AGENTS_OUTPUT}" "${AGENT_ID}"
assert_contains "agent list all" "${ALL_AGENTS_OUTPUT}" "core-flow-agent"

TARGET_OUTPUT="$(hubu user spending-target set --amount 50)"
assert_contains "spending target set" "${TARGET_OUTPUT}" "Spending target set (advisory)"
assert_contains "spending target set" "${TARGET_OUTPUT}" 'target: $50.00'
assert_contains "spending target set" "${TARGET_OUTPUT}" 'allocated: $0.00'
TARGET_ID="$(awk '/target_id:/ { print $2; exit }' <<< "${TARGET_OUTPUT}")"
[[ "${TARGET_ID}" == tgt_* ]] || fail "could not parse public spending target id"

BUDGET_OUTPUT="$(hubu budget create --agent-id "${AGENT_ID}" --amount 75 --ending-before 2999-01-01T00:00:00Z)"
assert_contains "budget create" "${BUDGET_OUTPUT}" "Budget created"
assert_contains "budget create" "${BUDGET_OUTPUT}" 'limit: $75.00'
assert_contains "budget create" "${BUDGET_OUTPUT}" 'remaining: $75.00'
assert_contains "budget create" "${BUDGET_OUTPUT}" "Spending target warning (advisory)"
assert_contains "budget create" "${BUDGET_OUTPUT}" "target_id: ${TARGET_ID}"
assert_contains "budget create" "${BUDGET_OUTPUT}" 'exceeded by: $25.00'
ACTIVE_BUDGET_ID="$(awk '/budget_id:/ { print $2; exit }' <<< "${BUDGET_OUTPUT}")"
[[ "${ACTIVE_BUDGET_ID}" == bgt_* ]] || fail "could not parse active public budget id"

ALLOW_OUTPUT="$(hubu spend --operation-key integration-allow --account-id "${ACCOUNT_ID}" --amount 20 --reason "Purchase API credits")"
assert_contains "allowed spend" "${ALLOW_OUTPUT}" "decision: allow"
assert_contains "allowed spend" "${ALLOW_OUTPUT}" "status: succeeded"
assert_contains "allowed spend" "${ALLOW_OUTPUT}" "owner_user: Alice Example (${USER_ID})"
assert_contains "allowed spend" "${ALLOW_OUTPUT}" "status: settled"
assert_contains "allowed spend" "${ALLOW_OUTPUT}" 'consumed: $20.00'
assert_contains "allowed spend" "${ALLOW_OUTPUT}" 'frozen: $0.00'
assert_contains "allowed spend" "${ALLOW_OUTPUT}" 'remaining: $55.00'
assert_not_contains "allowed spend" "${ALLOW_OUTPUT}" "Cap hold"

FAILED_OUTPUT="$(hubu spend --operation-key integration-failed --account-id "${ACCOUNT_ID}" --amount 15 --reason "Failed merchant payout" --merchant fail)"
assert_contains "failed payment spend" "${FAILED_OUTPUT}" "decision: allow"
assert_contains "failed payment spend" "${FAILED_OUTPUT}" "status: failed"
assert_contains "failed payment spend" "${FAILED_OUTPUT}" "status: released"
assert_contains "failed payment spend" "${FAILED_OUTPUT}" 'consumed: $20.00'
assert_contains "failed payment spend" "${FAILED_OUTPUT}" 'frozen: $0.00'
assert_contains "failed payment spend" "${FAILED_OUTPUT}" 'remaining: $55.00'

OVER_BUDGET_OUTPUT="$(hubu spend --operation-key integration-over-budget --account-id "${ACCOUNT_ID}" --amount 60 --reason "Over budget purchase")"
assert_contains "over budget spend" "${OVER_BUDGET_OUTPUT}" "decision: deny"
assert_contains "over budget spend" "${OVER_BUDGET_OUTPUT}" "budget does not have enough remaining balance"
if [[ "${OVER_BUDGET_OUTPUT}" == *"Payment"* ]]; then
  printf '%s\n' "${OVER_BUDGET_OUTPUT}" >&2
  fail "over budget spend should not create a payment"
fi
if [[ "${OVER_BUDGET_OUTPUT}" == *"Budget hold"* ]]; then
  printf '%s\n' "${OVER_BUDGET_OUTPUT}" >&2
  fail "over budget spend should not create a budget hold"
fi

NEEDS_APPROVAL_OUTPUT="$(hubu spend --operation-key integration-needs-approval --account-id "${ACCOUNT_ID}" --amount 120 --reason "Large API credit purchase")"
assert_contains "approval spend" "${NEEDS_APPROVAL_OUTPUT}" "decision: needs_approval"
if [[ "${NEEDS_APPROVAL_OUTPUT}" == *"Payment"* ]]; then
  printf '%s\n' "${NEEDS_APPROVAL_OUTPUT}" >&2
  fail "needs_approval spend should not create a payment"
fi

DENY_OUTPUT="$(hubu spend --operation-key integration-deny --account-id "${ACCOUNT_ID}" --amount 20 --reason "Blocked merchant purchase" --merchant blocked-merchant)"
assert_contains "denied spend" "${DENY_OUTPUT}" "decision: deny"
assert_contains "denied spend" "${DENY_OUTPUT}" "merchant is blocked by the starter policy"
if [[ "${DENY_OUTPUT}" == *"Payment"* ]]; then
  printf '%s\n' "${DENY_OUTPUT}" >&2
  fail "denied spend should not create a payment"
fi

BALANCE_OUTPUT="$(hubu budget list)"
assert_contains "budget list" "${BALANCE_OUTPUT}" 'limit: $75.00'
assert_contains "budget list" "${BALANCE_OUTPUT}" 'consumed: $20.00'
assert_contains "budget list" "${BALANCE_OUTPUT}" 'frozen: $0.00'
assert_contains "budget list" "${BALANCE_OUTPUT}" 'remaining: $55.00'
TARGET_STATUS_OUTPUT="$(hubu user spending-target show)"
assert_contains "spending target show" "${TARGET_STATUS_OUTPUT}" "${TARGET_ID}"
assert_contains "spending target show" "${TARGET_STATUS_OUTPUT}" 'target: $50.00'
assert_contains "spending target show" "${TARGET_STATUS_OUTPUT}" 'allocated: $75.00'
assert_contains "spending target show" "${TARGET_STATUS_OUTPUT}" 'exceeded by: $25.00'
assert_contains "spending target show" "${TARGET_STATUS_OUTPUT}" 'enforcement: advisory only'

AGENT_BUDGET_OUTPUT="$(hubu budget create --agent-id "${AGENT_ID}" --amount 5 --starting-at 2999-01-01T00:00:00Z --ending-before 2999-01-02T00:00:00Z)"
assert_contains "agent budget create" "${AGENT_BUDGET_OUTPUT}" "Budget created"
assert_contains "agent budget create" "${AGENT_BUDGET_OUTPUT}" "agent_id: ${AGENT_ID}"
assert_contains "agent budget create" "${AGENT_BUDGET_OUTPUT}" 'limit: $5.00'
AGENT_BUDGET_LIST_OUTPUT="$(hubu budget list)"
assert_contains "agent budget list" "${AGENT_BUDGET_LIST_OUTPUT}" "agent_id: ${AGENT_ID}"
assert_contains "agent budget list" "${AGENT_BUDGET_LIST_OUTPUT}" "status: scheduled"
SCHEDULED_BUDGET_ID="$(awk '/budget_id:/ { print $2; exit }' <<< "${AGENT_BUDGET_OUTPUT}")"
[[ "${SCHEDULED_BUDGET_ID}" == bgt_* ]] || fail "could not parse scheduled public budget id"
UPDATE_REASON="Raise the cumulative total cap"
UPDATE_ARGS=(budget update --budget-id "${ACTIVE_BUDGET_ID}" --amount 80 --reason "${UPDATE_REASON}")
stop_server
start_server 'timeout,deny,confirm'
BEFORE_UPDATE="$(hubu budget history --budget-id "${ACTIVE_BUDGET_ID}")"
for refusal in owner_presence_timeout owner_presence_denied; do
  UPDATE_STATUS=0
  REFUSED_UPDATE="$(hubu "${UPDATE_ARGS[@]}" --yes 2>&1)" || UPDATE_STATUS=$?
  [[ "${UPDATE_STATUS}" == "3" ]] || fail "budget refusal did not exit with status 3"
  assert_contains "budget refusal" "${REFUSED_UPDATE}" "Waiting for the owner to confirm on this Mac…"
  assert_contains "budget refusal" "${REFUSED_UPDATE}" "${refusal}"
  [[ "$(hubu budget history --budget-id "${ACTIVE_BUDGET_ID}")" == "${BEFORE_UPDATE}" ]] || fail "budget changed without confirmation"
done
UPDATED_BUDGET_OUTPUT="$(hubu "${UPDATE_ARGS[@]}")"
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" "Budget update applied"
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" "budget_id: ${ACTIVE_BUDGET_ID}"
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" "pinned_revision: 1  current_revision: 1"
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" 'current_total: $75.00  consumed: $20.00  frozen: $0.00'
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" 'proposed_total: $80.00  projected_remaining: $60.00'
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" "reason: \"${UPDATE_REASON}\""
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" "revision: 2"
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" "predecessor_revision: 1"
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" 'limit: $80.00  consumed: $20.00  frozen: $0.00  remaining: $60.00'
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" "current_revision: 2"
assert_contains "budget update" "${UPDATED_BUDGET_OUTPUT}" "idempotent_replay: false"

REPLAYED_BUDGET_OUTPUT="$(hubu budget update --budget-id "${ACTIVE_BUDGET_ID}" --amount 80 --expected-revision 1 --reason "${UPDATE_REASON}" --yes)"
assert_contains "exact budget update replay" "${REPLAYED_BUDGET_OUTPUT}" "Budget update replayed"
assert_contains "exact budget update replay" "${REPLAYED_BUDGET_OUTPUT}" "pinned_revision: 1  current_revision: 2"
assert_contains "exact budget update replay" "${REPLAYED_BUDGET_OUTPUT}" "revision: 2"
assert_contains "exact budget update replay" "${REPLAYED_BUDGET_OUTPUT}" "current_revision: 2"
assert_contains "exact budget update replay" "${REPLAYED_BUDGET_OUTPUT}" "idempotent_replay: true"

set +e
STALE_CHANGED_OUTPUT="$(hubu budget update --budget-id "${ACTIVE_BUDGET_ID}" --amount 81 --expected-revision 1 --reason "${UPDATE_REASON}" --yes 2>&1)"
STALE_CHANGED_STATUS=$?
set -e
[[ "${STALE_CHANGED_STATUS}" -ne 0 ]] || fail "changed stale budget update unexpectedly succeeded"
assert_contains "changed stale budget update" "${STALE_CHANGED_OUTPUT}" "HTTP 409"
assert_contains "changed stale budget update" "${STALE_CHANGED_OUTPUT}" "budget revision conflict"
assert_not_contains "changed stale budget update" "${STALE_CHANGED_OUTPUT}" "retrying once"

BUDGET_HISTORY_OUTPUT="$(hubu budget history --budget-id "${ACTIVE_BUDGET_ID}")"
assert_contains "budget history" "${BUDGET_HISTORY_OUTPUT}" "Current logical budget"
assert_contains "budget history" "${BUDGET_HISTORY_OUTPUT}" "budget_id: ${ACTIVE_BUDGET_ID}"
assert_contains "budget history" "${BUDGET_HISTORY_OUTPUT}" 'limit: $80.00  consumed: $20.00  frozen: $0.00  remaining: $60.00'
assert_contains "budget history" "${BUDGET_HISTORY_OUTPUT}" "current_revision: 2"
assert_contains "budget history" "${BUDGET_HISTORY_OUTPUT}" "Immutable version history"
assert_contains "budget history" "${BUDGET_HISTORY_OUTPUT}" "revision: 1"
assert_contains "budget history" "${BUDGET_HISTORY_OUTPUT}" "revision: 2"
assert_contains "budget history" "${BUDGET_HISTORY_OUTPUT}" "[current]"
[[ "$(grep -c '^  revision:' <<< "${BUDGET_HISTORY_OUTPUT}")" -eq 2 ]] || fail "budget history did not contain exactly revisions 1 and 2"
[[ "$(grep -c 'consumed:' <<< "${BUDGET_HISTORY_OUTPUT}")" -eq 1 ]] || fail "budget history repeated mutable balance on immutable versions"

BUDGET_HELP_OUTPUT="$(hubu budget --help)"
assert_not_contains "budget help" "${BUDGET_HELP_OUTPUT}" "budget replace"
set +e
RETIRED_COMMAND_OUTPUT="$(hubu budget replace --budget-id "${ACTIVE_BUDGET_ID}" --amount 80 2>&1)"
RETIRED_COMMAND_STATUS=$?
set -e
[[ "${RETIRED_COMMAND_STATUS}" -ne 0 ]] || fail "retired budget replace command unexpectedly succeeded"
assert_contains "retired budget command" "${RETIRED_COMMAND_OUTPUT}" 'unknown budget command `replace`'
FLOW_AUTH_TOKEN="$(<"${HUBU_AUTH_TOKEN_FILE}")"
RETIRED_ROUTE_RESPONSE="$(curl --silent --show-error --write-out $'\n%{http_code}' --request POST --header "Authorization: Bearer ${FLOW_AUTH_TOKEN}" --header 'Content-Type: application/json' --data '{"budget_id":"'"${ACTIVE_BUDGET_ID}"'","amount_cents":8000}' "${FLOW_URL}/budgets/replace")"
RETIRED_ROUTE_STATUS="${RETIRED_ROUTE_RESPONSE##*$'\n'}"
[[ "${RETIRED_ROUTE_STATUS}" != "200" ]] || fail "retired /budgets/replace route unexpectedly succeeded"
assert_contains "retired budget route" "${RETIRED_ROUTE_RESPONSE}" "no route for POST /budgets/replace"

REVOKED_BUDGET_OUTPUT="$(hubu budget revoke --budget-id "${ACTIVE_BUDGET_ID}")"
assert_contains "budget revoke" "${REVOKED_BUDGET_OUTPUT}" "Budget revoked"
assert_contains "budget revoke" "${REVOKED_BUDGET_OUTPUT}" "budget_id: ${ACTIVE_BUDGET_ID}"
assert_contains "budget revoke" "${REVOKED_BUDGET_OUTPUT}" "status: revoked"
ACTIVE_BUDGET_LIST_OUTPUT="$(hubu budget list)"
assert_not_contains "active budget list" "${ACTIVE_BUDGET_LIST_OUTPUT}" "status: revoked"
ALL_BUDGET_LIST_OUTPUT="$(hubu budget list --all)"
assert_contains "all budget list" "${ALL_BUDGET_LIST_OUTPUT}" "status: revoked"

LEDGER_OUTPUT="$(hubu ledger list)"
BUDGET_LEDGER_OUTPUT="$(hubu ledger list --agent-id "${AGENT_ID}" --budget-id "${ACTIVE_BUDGET_ID}" --limit 1)"
LEGACY_LEDGER_OUTPUT="$(curl --fail --silent --show-error --header "Authorization: Bearer ${FLOW_AUTH_TOKEN}" "${FLOW_URL}/ledger")"
python3 - "${USER_ID}" "${AGENT_ID}" "${ACCOUNT_ID}" "${ACTIVE_BUDGET_ID}" "${LEDGER_OUTPUT}" "${BUDGET_LEDGER_OUTPUT}" "${LEGACY_LEDGER_OUTPUT}" <<'PYTHON'
import json
import sys

owner, agent, account, budget = sys.argv[1:5]
ledger, scoped, legacy = map(json.loads, sys.argv[5:8])
assert ledger["schema_version"] == "hubu-history-v1"
assert len(ledger["transactions"]) == 1
transaction = ledger["transactions"][0]
assert transaction["kind"] == "wallet_payment"
assert transaction["agent_id"] == agent
assert transaction["account_id"] == account
assert transaction["budget_id"] == budget
assert transaction["budget_charge_delta"] == {"units": "20000000", "scale": 6}
assert transaction["source_reference"]["redacted"] is True
assert transaction["source_reference"]["digest"].startswith("sha256:")
entries = transaction["entries"]
assert len(entries) == 2
assert {entry["direction"] for entry in entries} == {"debit", "credit"}
for entry in entries:
    amount = entry["amount"]
    assert isinstance(amount["amount"], str)
    assert amount["currency"].upper() == "USD"
    assert int(amount["amount"]) * 10 ** (18 - amount["scale"]) == 20 * 10 ** 18
assert scoped["transactions"] == ledger["transactions"]
assert scoped["coverage"]["consumed_amount"]["units"] == "20000000"
assert scoped["coverage"]["recorded_budget_charges"]["units"] == "20000000"
assert scoped["coverage"]["unaccounted_consumption"]["units"] == "0"
assert scoped["next_cursor"] is None
# The compatibility route retains wallet identity, owner and rail provenance.
assert len(legacy["transactions"]) == 1
old = legacy["transactions"][0]
assert old["id"] == transaction["id"]
assert old["owner_user_id"] == owner
assert old["owner_user_name"] == "Alice Example"
assert "via fiat_mock" in old["description"]
assert {entry["id"] for entry in old["entries"]} == {entry["id"] for entry in entries}
assert all(entry["amount"]["units"] == "20000000" and entry["owner_user_id"] == owner for entry in old["entries"])
PYTHON

hubu budget create --agent-id "${AGENT_ID}" --amount 400 --ending-before 2999-01-01T00:00:00Z >/dev/null
SECOND_APPROVAL_OUTPUT="$(hubu spend authorize --operation-key integration-second-approval --account-id "${ACCOUNT_ID}" --amount 130 --reason "Review a second purchase")"
FIRST_APPROVAL_ID="$(extract_field "${NEEDS_APPROVAL_OUTPUT}" "approval_request_id")"
SECOND_APPROVAL_ID="$(extract_field "${SECOND_APPROVAL_OUTPUT}" "approval_request_id")"
[[ -n "${FIRST_APPROVAL_ID}" && -n "${SECOND_APPROVAL_ID}" ]] || fail "could not identify queued approvals"

stop_server
start_server 'deny,confirm'
QUEUE_STATUS=0
QUEUE_OUTPUT="$(hubu approvals 2>&1)" || QUEUE_STATUS=$?
[[ "${QUEUE_STATUS}" == "3" ]] || fail "approval queue did not report the refusal"
assert_contains "approval queue" "${QUEUE_OUTPUT}" "Reviewing 1 of 2 (\"${FIRST_APPROVAL_ID}\")"
assert_contains "approval queue" "${QUEUE_OUTPUT}" "Reviewing 2 of 2 (\"${SECOND_APPROVAL_ID}\")"
assert_contains "first queued approval" "$(hubu spend approval get --approval-request-id "${FIRST_APPROVAL_ID}")" "status: denied"
assert_contains "second queued approval" "$(hubu spend approval get --approval-request-id "${SECOND_APPROVAL_ID}")" "status: approved"
PRESENCE_RECORDS="$(curl --fail --silent --show-error --header "Authorization: Bearer ${FLOW_AUTH_TOKEN}" "${FLOW_URL}/governance/owner-presence?limit=2")"
assert_contains "first dialog reason" "${PRESENCE_RECORDS}" "(1 of 2)"
assert_contains "second dialog reason" "${PRESENCE_RECORDS}" "(2 of 2)"
assert_contains "empty approval queue" "$(hubu approvals)" "No spend is waiting for approval."

printf 'integration-core-flow passed\n'
