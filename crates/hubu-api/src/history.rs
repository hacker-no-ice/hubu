//! Explicit public history projections. Never serialize persisted evidence,
//! capabilities, operation keys, or provider-controlled strings wholesale.
use super::*;
use hubu_common::ids::AgentAccountId;
use hubu_core::{ledger::TransactionRecord, persistence::HistorySnapshot};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const VERSION: &str = "hubu-history-v1";

fn digest(value: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(value.as_bytes()))
}
fn reference(value: Option<&str>) -> Value {
    value
        .map(|v| json!({"digest": digest(v), "redacted": true}))
        .unwrap_or(Value::Null)
}
pub(super) fn decode(value: &str) -> Result<String> {
    let mut bytes = Vec::new();
    let mut input = value.bytes();
    while let Some(b) = input.next() {
        match b {
            b'+' => bytes.push(b' '),
            b'%' => {
                let a = input.next().and_then(|v| (v as char).to_digit(16));
                let b = input.next().and_then(|v| (v as char).to_digit(16));
                bytes.push(match (a, b) {
                    (Some(a), Some(b)) => (a * 16 + b) as u8,
                    _ => return Err(anyhow!("invalid query encoding")),
                });
            }
            _ => bytes.push(b),
        }
    }
    String::from_utf8(bytes).map_err(|_| anyhow!("invalid query encoding"))
}
fn query(request: &HttpRequest, allowed: &[&str]) -> Result<BTreeMap<String, String>> {
    let mut query = BTreeMap::new();
    for (key, value) in &request.query {
        let key = decode(key)?;
        if !allowed.contains(&key.as_str()) || query.contains_key(&key) {
            return Err(anyhow!("unknown or duplicate history query parameter"));
        }
        let value = decode(value)?;
        if value.is_empty() {
            return Err(anyhow!("empty history query parameter"));
        }
        query.insert(key, value);
    }
    Ok(query)
}
struct Selection {
    agent: Option<AgentId>,
    account: Option<AgentAccountId>,
    budget: Option<BudgetId>,
    session_id: Option<String>,
}
impl Selection {
    fn matches_session(&self, session_id: Option<&str>) -> bool {
        self.session_id
            .as_deref()
            .is_none_or(|id| Some(id) == session_id)
    }
}
/// Resolves the filters. An agent, account or budget outside the scope is
/// unknown, with the same error as an id that does not exist.
fn selection(
    query: &BTreeMap<String, String>,
    user: &UserContext,
    scope: &ReadScope,
    state: &ServerState,
) -> Result<Selection> {
    let mut agent = query
        .get("agent_id")
        .map(|id| scope.resolve_agent(id, user, state))
        .transpose()?;
    let account = if let Some(id) = query.get("account_id") {
        let registration = state
            .registration
            .lock()
            .map_err(|_| anyhow!("registration lock poisoned"))?;
        let account = registration
            .account_for_pub_id(id)?
            .filter(|a| a.owner_user_id == user.user_id && scope.admits_account(&a.id))
            .ok_or_else(|| anyhow!("unknown owned account"))?;
        if agent.as_ref().is_some_and(|a| a != &account.agent_id) {
            return Err(anyhow!("account does not belong to selected agent"));
        }
        agent = Some(account.agent_id.clone());
        Some(account.id)
    } else {
        None
    };
    let budget = query
        .get("budget_id")
        .map(|id| resolve_budget_id_for_user(id, user, scope, state))
        .transpose()?;
    if budget.is_some() && !query.contains_key("agent_id") {
        return Err(anyhow!("budget history requires agent_id"));
    }
    Ok(Selection {
        agent,
        account,
        budget,
        session_id: query.get("session_id").cloned(),
    })
}
/// The owner's history, narrowed once to one account for an agent's own
/// credential. Every history read goes through here.
fn snapshot(state: &ServerState, scope: &ReadScope, user: &UserContext) -> Result<HistorySnapshot> {
    let mut data = state
        .governance
        .lock()
        .map_err(|_| anyhow!("governance lock poisoned"))?
        .history_snapshot(&user.user_id)?;
    if let ReadScope::Account {
        agent_id,
        account_id,
        ..
    } = scope
    {
        narrow_to_account(&mut data, agent_id, account_id);
    }
    Ok(data)
}

/// Keeps only the records that belong to one agent account. A posting
/// belongs to it when its metadata names the account; one without that
/// metadata cannot be attributed and is dropped.
fn narrow_to_account(data: &mut HistorySnapshot, agent: &AgentId, account: &AgentAccountId) {
    data.owned_agent_accounts
        .retain(|owned_agent, owned_account| owned_agent == agent && owned_account == account);
    data.transactions.retain(|t| {
        t.metadata.as_ref().is_some_and(|m| {
            m.agent_id.as_ref() == Some(agent) && m.agent_account_id.as_ref() == Some(account)
        })
    });
    data.decisions
        .retain(|d| &d.request.agent_id == agent && &d.request.agent_account_id == account);
    let decisions: HashSet<_> = data.decisions.iter().map(|d| d.id.clone()).collect();
    data.authorization_outcomes
        .retain(|id, _| decisions.contains(id));
    data.void_reasons.retain(|id, _| decisions.contains(id));
    data.tokens
        .retain(|t| decisions.contains(&t.spend_decision_id));
    let tokens: HashSet<_> = data.tokens.iter().map(|t| t.id.clone()).collect();
    data.claims
        .retain(|c| tokens.contains(&c.spend_auth_token_id));
    let claims: HashSet<_> = data.claims.iter().map(|c| c.id.clone()).collect();
    data.receipts.retain(|r| claims.contains(&r.claim_id));
    data.budgets.retain(|b| &b.agent_id == agent);
    let budgets: HashSet<_> = data.budgets.iter().map(|b| b.id.clone()).collect();
    data.balances.retain(|b| budgets.contains(&b.budget_id));
    data.current_budget_versions
        .retain(|v| budgets.contains(&v.budget_id));
    data.holds.retain(|h| budgets.contains(&h.budget_id));
}

fn validate_budget(selection: &Selection, data: &HistorySnapshot) -> Result<()> {
    if let Some(id) = &selection.budget {
        if !data
            .budgets
            .iter()
            .any(|b| &b.id == id && Some(&b.agent_id) == selection.agent.as_ref())
        {
            return Err(anyhow!("unknown owned agent budget"));
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u32,
    binding: String,
    after: (String, String),
    ceiling: (String, String),
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex(value: &str) -> Result<Vec<u8>> {
    if value.len() > 4096 || !value.len().is_multiple_of(2) || !value.is_ascii() {
        return Err(anyhow!("invalid history cursor"));
    }
    (0..value.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&value[i..i + 2], 16).map_err(|_| anyhow!("invalid history cursor"))
        })
        .collect()
}
fn page(
    mut records: Vec<Value>,
    query: &BTreeMap<String, String>,
    owner: &UserId,
    scope: &ReadScope,
    kind: &str,
) -> Result<(Vec<Value>, Option<String>)> {
    let limit = query
        .get("limit")
        .map(|v| v.parse::<usize>())
        .transpose()?
        .unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(anyhow!("history limit must be between 1 and 100"));
    }
    let filters: BTreeMap<_, _> = query
        .iter()
        .filter(|(k, _)| k.as_str() != "cursor" && k.as_str() != "limit")
        .collect();
    // Preserve existing owner cursors. Account cursors also bind the
    // credential's account when the request has no explicit account filter.
    let binding = digest(&match scope {
        ReadScope::Owner => serde_json::to_string(&(owner, kind, filters))?,
        ReadScope::Account { account_id, .. } => {
            serde_json::to_string(&(owner, account_id, kind, filters))?
        }
    });
    let key = |r: &Value| {
        (
            DateTime::parse_from_rfc3339(r["created_at"].as_str().unwrap())
                .expect("history projections contain valid timestamps")
                .with_timezone(&Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            r["id"].as_str().unwrap().to_owned(),
        )
    };
    records.sort_by_key(|r| std::cmp::Reverse(key(r)));
    let cursor = query
        .get("cursor")
        .map(|v| -> Result<Cursor> {
            serde_json::from_slice(&unhex(v)?).map_err(|_| anyhow!("invalid history cursor"))
        })
        .transpose()?;
    let ceiling = if let Some(cursor) = &cursor {
        if cursor.version != 1 || cursor.binding != binding {
            return Err(anyhow!("history cursor does not match query"));
        }
        records.retain(|r| key(r) < cursor.after && key(r) <= cursor.ceiling);
        cursor.ceiling.clone()
    } else {
        records.first().map(key).unwrap_or_default()
    };
    let more = records.len() > limit;
    records.truncate(limit);
    let next = if more {
        Some(hex(&serde_json::to_vec(&Cursor {
            version: 1,
            binding,
            after: key(records.last().unwrap()),
            ceiling,
        })?))
    } else {
        None
    };
    Ok((records, next))
}

fn owned_metadata<'a>(
    record: &'a TransactionRecord,
    data: &HistorySnapshot,
) -> Option<&'a hubu_core::ledger::TransactionMetadata> {
    record
        .metadata
        .as_ref()
        .filter(|m| match (&m.agent_id, &m.agent_account_id) {
            (Some(agent), Some(account)) => data.owned_agent_accounts.get(agent) == Some(account),
            (None, None) => true,
            _ => false,
        })
}
fn linked_context<'a>(
    record: &'a TransactionRecord,
    data: &HistorySnapshot,
) -> Option<&'a hubu_core::ledger::GovernedSpendContext> {
    let meta = owned_metadata(record, data)?;
    meta.context.as_ref().filter(|c| {
        meta.agent_id.as_ref() == Some(&c.agent_id)
            && meta.agent_account_id.as_ref() == Some(&c.agent_account_id)
            && data
                .budgets
                .iter()
                .any(|b| b.id == c.budget_id && b.agent_id == c.agent_id)
            && data.holds.iter().any(|h| {
                h.spend_decision_id == c.spend_decision_id
                    && h.budget_id == c.budget_id
                    && h.budget_version_id == c.budget_version_id
            })
            && data.decisions.iter().any(|d| {
                d.id == c.spend_decision_id
                    && d.request.agent_id == c.agent_id
                    && d.request.agent_account_id == c.agent_account_id
            })
    })
}

fn transaction(
    record: &TransactionRecord,
    data: &HistorySnapshot,
    state: &ServerState,
) -> Result<Value> {
    let meta = record.metadata.as_ref();
    let context = linked_context(record, data);
    let agent = owned_metadata(record, data).and_then(|m| m.agent_id.as_ref());
    let account = owned_metadata(record, data).and_then(|m| m.agent_account_id.as_ref());
    let ids = match (agent, account) {
        (Some(a), Some(b)) => Some(public_ids_for_agent_account(a, b, state)?),
        _ => None,
    };
    let decision =
        context.and_then(|c| data.decisions.iter().find(|d| d.id == c.spend_decision_id));
    let claim = decision.and_then(|d| {
        data.claims
            .iter()
            .find(|c| c.agent_id == d.request.agent_id && c.operation_key == d.operation_key)
    });
    let provider = decision
        .and_then(|d| d.request.execution_scope.as_ref())
        .and_then(|scope| {
            trusted_execution_scope_catalog()
                .into_iter()
                .find(|s| s.same_catalog_entry(scope))
        })
        .map(|s| {
            json!({"provider":s.provider,
        "billing_merchant":s.billing_merchant})
        });
    // Decimal coefficient strings are data, not arbitrary evidence text.
    for entry in &record.entries {
        entry.amount.scaled()?;
    }
    if let Some(metadata) = meta {
        metadata.effective_cost.scaled()?;
    }
    // The charge exactly as recorded: µ units for new postings, whole cents
    // for legacy ones. `rounding_delta_amount` is measured against this.
    let recorded_charge = meta.and_then(|m| {
        match (
            m.budget_charge_delta,
            m.budget_charge_scale,
            m.budget_charge_delta_cents,
        ) {
            (Some(units), Some(scale), _) => Some(json!({"units":units.to_string(),"scale":scale})),
            (None, None, Some(cents)) => Some(json!({"units":cents.to_string(),"scale":2})),
            _ => None,
        }
    });
    let rounding = meta
        .and_then(|m| m.rounding_delta_amount.as_deref())
        .map(|v| v.parse::<i128>())
        .transpose()?
        .map(|v| v.to_string());
    let mut missing_evidence: Vec<&str> = record
        .missing_evidence
        .iter()
        .chain(meta.into_iter().flat_map(|m| m.missing_evidence.iter()))
        .filter(|s| {
            [
                "provider",
                "billing_merchant",
                "purpose",
                "source_evidence",
                "governed_context",
            ]
            .contains(&s.as_str())
        })
        .map(String::as_str)
        .collect();
    if meta.and_then(|m| m.context.as_ref()).is_some() && context.is_none() {
        missing_evidence.push("invalid_governed_context");
    }
    let owned_transaction = |id: &&hubu_common::ids::LedgerTransactionId| {
        data.transactions.iter().any(|t| &t.id == *id)
    };
    let entries: Vec<_> = record.entries.iter().map(|e| json!({"id":e.id,
        "account_id":e.account_id,
        "account_kind":e.account_kind,
        "session_id":e.session_id,
        "direction":match e.direction {hubu_wallet::LedgerDirection::Debit=>"debit",hubu_wallet::LedgerDirection::Credit=>"credit"},
        "amount":e.amount})).collect();
    Ok(json!({"id":record.id,
        "created_at":record.created_at.to_rfc3339(),
        "kind":record.kind.as_str(),
        "session_id":record.session_id(),
        "agent_id":ids.as_ref().map(|i|&i.1),
        "account_id":ids.as_ref().map(|i|&i.0),
        "budget_id":context.map(|c|public_budget_id(&c.budget_id)),
        "budget_version_id":context.map(|c|public_budget_version_id(&c.budget_version_id)),
        "authorization_id":context.map(|c|c.spend_decision_id.to_string()),
        "claim_id":claim.map(|c|c.id.to_string()),
        "settlement_id":claim.and_then(|c|c.settlement_id.as_ref()).map(ToString::to_string),
        "provider":provider.as_ref().map(|p|&p["provider"]),
        "billing_merchant":provider.as_ref().map(|p|&p["billing_merchant"]),
        "effective_cost":meta.map(|m|&m.effective_cost),
        "cost_semantics":meta.map(|m|if m.kind==hubu_core::ledger::TransactionKind::Adjustment {"corrected_total"} else {"original_total"}),
        "purpose_reference":reference(meta.and_then(|m|m.purpose.as_deref())),
        "budget_charge_delta":recorded_charge,

        "rounding_delta_amount":rounding,
        "original_transaction_id":meta.and_then(|m|m.original_transaction_id.as_ref()).filter(owned_transaction),
        "previous_transaction_id":meta.and_then(|m|m.previous_transaction_id.as_ref()).filter(owned_transaction),
        "source_reference":reference(meta.map(|m|m.source_key.as_str())),
        "adjustment_evidence_reference":reference(meta.and_then(|m|m.adjustment_evidence.as_deref())),
        "legacy_backfill":meta.is_some_and(|m|m.legacy_backfill),
        "coverage":{"has_budget_context":context.is_some(),
        "missing_evidence_count":record.missing_evidence.len()+meta.map(|m|m.missing_evidence.len()).unwrap_or_default()+usize::from(meta.and_then(|m|m.context.as_ref()).is_some() && context.is_none()),
        "missing_evidence":missing_evidence,
        "raw_evidence_redacted":true},
        "entries":entries}))
}

pub(super) fn ledger(
    request: &HttpRequest,
    scope: &ReadScope,
    state: &ServerState,
) -> Result<Value> {
    let query = query(
        request,
        &[
            "agent_id",
            "account_id",
            "budget_id",
            "session_id",
            "limit",
            "cursor",
        ],
    )?;
    let user = scope.user_context(state)?;
    let selected = selection(&query, &user, scope, state)?;
    let data = snapshot(state, scope, &user)?;
    validate_budget(&selected, &data)?;
    validate_charge_chains(&data)?;
    let now = Utc::now();
    let matching: Vec<_> = data
        .transactions
        .iter()
        .filter(|t| {
            let m = owned_metadata(t, &data);
            let c = linked_context(t, &data);
            selected
                .agent
                .as_ref()
                .is_none_or(|a| m.and_then(|m| m.agent_id.as_ref()) == Some(a))
                && selected
                    .account
                    .as_ref()
                    .is_none_or(|a| m.and_then(|m| m.agent_account_id.as_ref()) == Some(a))
                && selected.matches_session(t.session_id())
                && selected
                    .budget
                    .as_ref()
                    .is_none_or(|b| c.is_some_and(|c| &c.budget_id == b))
        })
        .collect();
    let coverage = if let Some(id) = &selected.budget {
        let budget = data.budgets.iter().find(|b| &b.id == id).unwrap();
        let balance = data
            .balances
            .iter()
            .find(|b| &b.budget_id == id)
            .ok_or_else(|| anyhow!("missing budget balance"))?;
        // Full-budget sum, independently of page size and account filter.
        let total: i128 = data
            .transactions
            .iter()
            .filter(|t| {
                linked_context(t, &data).is_some_and(|c| {
                    &c.budget_id == id && Some(&c.agent_id) == selected.agent.as_ref()
                })
            })
            .filter_map(|t| t.metadata.as_ref())
            .map(|m| m.budget_charge_units())
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .map(i128::from)
            .sum();
        let total = Amount::from_units(i64::try_from(total)?);
        let unaccounted = balance
            .consumed_amount
            .checked_sub(total)
            .ok_or_else(|| anyhow!("coverage overflow"))?;
        json!({"budget_id":public_budget_id(id),
        "agent_id":query.get("agent_id"),
        "currency":budget.currency.to_string(),
        "consumed_amount":money(balance.consumed_amount,budget.currency),
        "recorded_budget_charges":money(total,budget.currency),
        "unaccounted_consumption":money(unaccounted,budget.currency),



        "pending_hold_count":data.holds.iter().filter(|h|&h.budget_id==id && (matches!(h.status,BudgetHoldStatus::Claimed) || (matches!(h.status,BudgetHoldStatus::Frozen) && h.expires_at>now))).count(),
        "owner_transactions_without_budget_context":data.transactions.iter().filter(|t|linked_context(t,&data).is_none()).count(),
        "historical_wallet_reconciliation_complete":false})
    } else {
        Value::Null
    };
    let records = matching
        .into_iter()
        .map(|t| transaction(t, &data, state))
        .collect::<Result<Vec<_>>>()?;
    let (transactions, next_cursor) = page(records, &query, &user.user_id, scope, "ledger")?;
    Ok(json!({"schema_version":VERSION,
        "transactions":transactions,
        "coverage":coverage,
        "next_cursor":next_cursor}))
}

/// The trusted catalog entry a governed posting was authorized against.
fn trusted_scope(
    context: Option<&hubu_core::ledger::GovernedSpendContext>,
    data: &HistorySnapshot,
) -> Option<ExecutionScope> {
    let id = &context?.spend_decision_id;
    let decision = data.decisions.iter().find(|d| &d.id == id)?;
    let scope = decision.request.execution_scope.as_ref()?;
    trusted_execution_scope_catalog()
        .into_iter()
        .find(|s| s.same_catalog_entry(scope))
}

/// An exact sum of scale-18 units, trimmed to at least two fractional digits.
fn exact_sum(units: i128, currency: &str) -> Value {
    let (mut amount, mut scale) = (units, 18_u32);
    while scale > 2 && amount % 10 == 0 {
        amount /= 10;
        scale -= 1;
    }
    let magnitude = amount.unsigned_abs();
    let per_major = 10_u128.pow(scale);
    let sign = if amount < 0 { "-" } else { "" };
    let display = format!(
        "{sign}{}.{:0width$}",
        magnitude / per_major,
        magnitude % per_major,
        width = scale as usize
    );
    json!({"amount":amount.to_string(),"scale":scale,"currency":currency,"display":display})
}

#[derive(Default)]
struct SpendTotal {
    units: i128,
    postings: u64,
}
impl SpendTotal {
    fn add(&mut self, units: i128) -> Result<()> {
        self.units = self
            .units
            .checked_add(units)
            .ok_or_else(|| anyhow!("spend summary overflow"))?;
        self.postings += 1;
        Ok(())
    }
}

/// Read-only spend totals over the owner's ledger. Each correction chain counts
/// once, at its latest corrected total, and is attributed (agent, billing
/// merchant, day) by its original posting. Sums stay exact and per currency.
pub(super) fn spend_summary(
    request: &HttpRequest,
    scope: &ReadScope,
    state: &ServerState,
) -> Result<Value> {
    let query = query(request, &["agent_id", "account_id", "session_id", "days"])?;
    let days = query
        .get("days")
        .map(|v| v.parse::<i64>())
        .transpose()?
        .unwrap_or(30);
    if !(1..=366).contains(&days) {
        return Err(anyhow!("spend summary days must be between 1 and 366"));
    }
    let user = scope.user_context(state)?;
    let selected = selection(&query, &user, scope, state)?;
    let data = snapshot(state, scope, &user)?;
    let by_id: HashMap<_, _> = data.transactions.iter().map(|t| (&t.id, t)).collect();
    let superseded: std::collections::HashSet<_> = data
        .transactions
        .iter()
        .filter_map(|t| t.metadata.as_ref()?.previous_transaction_id.as_ref())
        .collect();
    let mut heads: HashMap<&hubu_common::ids::LedgerTransactionId, &TransactionRecord> =
        HashMap::new();
    for posting in &data.transactions {
        if superseded.contains(&posting.id) {
            continue;
        }
        let root = posting
            .metadata
            .as_ref()
            .and_then(|m| m.original_transaction_id.as_ref())
            .filter(|id| by_id.contains_key(id))
            .unwrap_or(&posting.id);
        let later = |a: &TransactionRecord, b: &TransactionRecord| {
            (a.created_at, a.id.to_string()) > (b.created_at, b.id.to_string())
        };
        heads
            .entry(root)
            .and_modify(|head| {
                if later(posting, head) {
                    *head = posting;
                }
            })
            .or_insert(posting);
    }
    let today = Utc::now().date_naive();
    let first_day = today - chrono::Duration::days(days - 1);
    let mut totals: BTreeMap<String, SpendTotal> = BTreeMap::new();
    let mut merchants: BTreeMap<(String, Option<String>), (Option<String>, SpendTotal)> =
        BTreeMap::new();
    let mut agents: BTreeMap<(String, Option<String>), SpendTotal> = BTreeMap::new();
    let mut sessions: BTreeMap<(String, Option<&str>), SpendTotal> = BTreeMap::new();
    let mut daily: BTreeMap<(String, String), SpendTotal> = BTreeMap::new();
    let mut public_agents: HashMap<AgentId, String> = HashMap::new();
    let mut unpriced = 0_u64;
    for (root_id, head) in heads {
        let root = by_id[root_id];
        let root_meta = owned_metadata(root, &data);
        let agent = root_meta.and_then(|m| m.agent_id.as_ref());
        let account = root_meta.and_then(|m| m.agent_account_id.as_ref());
        if !selected.matches_session(root.session_id())
            || selected.agent.as_ref().is_some_and(|a| agent != Some(a))
            || selected
                .account
                .as_ref()
                .is_some_and(|a| account != Some(a))
        {
            continue;
        }
        let Some(cost) = owned_metadata(head, &data).map(|m| &m.effective_cost) else {
            unpriced += 1;
            continue;
        };
        let units = cost.scaled()?;
        let currency = cost.currency.to_string();
        totals.entry(currency.clone()).or_default().add(units)?;
        let scope = trusted_scope(linked_context(root, &data), &data);
        let merchant = merchants
            .entry((
                currency.clone(),
                scope.as_ref().map(|s| s.billing_merchant.id.clone()),
            ))
            .or_insert_with(|| {
                (
                    scope
                        .as_ref()
                        .map(|s| s.billing_merchant.display_name.clone()),
                    SpendTotal::default(),
                )
            });
        merchant.1.add(units)?;
        let public_agent = match (agent, account) {
            (Some(agent), Some(account)) => Some(match public_agents.get(agent) {
                Some(id) => id.clone(),
                None => {
                    let id = public_ids_for_agent_account(agent, account, state)?.1;
                    public_agents.insert(agent.clone(), id.clone());
                    id
                }
            }),
            _ => None,
        };
        agents
            .entry((currency.clone(), public_agent))
            .or_default()
            .add(units)?;
        sessions
            .entry((currency.clone(), root.session_id()))
            .or_default()
            .add(units)?;
        let day = root.created_at.date_naive();
        if day >= first_day {
            daily
                .entry((day.to_string(), currency))
                .or_default()
                .add(units)?;
        }
    }
    let by_amount = |a: &Value, b: &Value| {
        let units = |v: &Value| {
            v["amount"]["amount"]
                .as_str()
                .and_then(|s| s.parse::<i128>().ok())
                .zip(v["amount"]["scale"].as_u64())
                .map(|(n, s)| n * 10_i128.pow(18 - s as u32))
                .unwrap_or_default()
        };
        a["amount"]["currency"]
            .as_str()
            .cmp(&b["amount"]["currency"].as_str())
            .then(units(b).cmp(&units(a)))
    };
    let mut by_merchant: Vec<Value> = merchants
        .into_iter()
        .map(|((currency, id), (name, t))| json!({"billing_merchant_id":id,"billing_merchant":name,"amount":exact_sum(t.units,&currency),"chain_count":t.postings}))
        .collect();
    by_merchant.sort_by(by_amount);
    let mut by_agent: Vec<Value> = agents
        .into_iter()
        .map(|((currency, agent), t)| json!({"agent_id":agent,"amount":exact_sum(t.units,&currency),"chain_count":t.postings}))
        .collect();
    by_agent.sort_by(by_amount);
    let mut by_session: Vec<Value> = sessions.into_iter()
        .map(|((currency, session_id), t)| json!({"session_id":session_id,"amount":exact_sum(t.units,&currency),"chain_count":t.postings}))
        .collect();
    by_session.sort_by(by_amount);
    Ok(json!({"schema_version":VERSION,
        "filters":{"agent_id":query.get("agent_id"),"account_id":query.get("account_id"), "session_id":selected.session_id},
        "basis":"latest_corrected_total_per_chain",
        "totals":totals.into_iter().map(|(currency,t)|json!({"amount":exact_sum(t.units,&currency),"chain_count":t.postings})).collect::<Vec<_>>(),
        "by_billing_merchant":by_merchant,
        "by_agent":by_agent,
        "by_session":by_session,
        "daily":{"days":days,"from":first_day.to_string(),"through":today.to_string(),
            "buckets":daily.into_iter().map(|((date,currency),t)|json!({"date":date,"amount":exact_sum(t.units,&currency),"chain_count":t.postings})).collect::<Vec<_>>()},
        "unpriced_chain_count":unpriced}))
}

fn effective_hold_status(hold: &BudgetHold, now: DateTime<Utc>) -> &'static str {
    if matches!(hold.status, BudgetHoldStatus::Frozen) && hold.expires_at <= now {
        "expired"
    } else {
        budget_hold_status_name(&hold.status)
    }
}
fn owned_decision(decision: &SpendDecisionRecord, data: &HistorySnapshot) -> bool {
    data.owned_agent_accounts.get(&decision.request.agent_id)
        == Some(&decision.request.agent_account_id)
}

fn authorization_record(
    decision: &SpendDecisionRecord,
    data: &HistorySnapshot,
    state: &ServerState,
    now: DateTime<Utc>,
) -> Result<Value> {
    if !owned_decision(decision, data) {
        return Err(anyhow!("unknown owned authorization record"));
    }
    let (account, agent) = public_ids_for_agent_account(
        &decision.request.agent_id,
        &decision.request.agent_account_id,
        state,
    )?;
    let token = data
        .tokens
        .iter()
        .find(|t| t.spend_decision_id == decision.id);
    let hold = data
        .holds
        .iter()
        .find(|h| h.spend_decision_id == decision.id);
    let claim = token.and_then(|t| data.claims.iter().find(|c| c.spend_auth_token_id == t.id));
    let receipt = claim.and_then(|c| data.receipts.iter().find(|r| r.claim_id == c.id));
    let status = if let Some(c) = claim {
        match c.status {
            SpendExecutorClaimStatus::Settled => "settled",
            SpendExecutorClaimStatus::Released => "released",
            SpendExecutorClaimStatus::Claimed if c.expires_at <= now => "reconciliation_required",
            _ => "claimed",
        }
    } else if let Some(h) = hold {
        match h.status {
            BudgetHoldStatus::Settled => "settled",
            BudgetHoldStatus::Released => "released",
            BudgetHoldStatus::Expired => "expired",
            _ if h.expires_at <= now => "expired",
            _ => "authorized",
        }
    } else {
        match data.authorization_outcomes.get(&decision.id) {
            Some(SpendAuthorizationDecision::PendingApproval) => "needs_approval",
            Some(SpendAuthorizationDecision::Denied) => "denied",
            Some(SpendAuthorizationDecision::Allowed) => "authorized",
            None => "unknown",
        }
    };
    let provider = decision
        .request
        .execution_scope
        .as_ref()
        .and_then(|scope| {
            trusted_execution_scope_catalog()
                .into_iter()
                .find(|s| s.same_catalog_entry(scope))
        })
        .map(|s| {
            json!({"provider":s.provider,
        "billing_merchant":s.billing_merchant})
        });
    let transactions: Vec<_> = data
        .transactions
        .iter()
        .filter(|t| linked_context(t, data).is_some_and(|c| c.spend_decision_id == decision.id))
        .map(|t| t.id.to_string())
        .collect();
    let receipt = receipt.map(|r| {
        let settlement_amount = json!({"amount":r.receipt.actual_vendor_cost.amount.to_string(), "scale":r.receipt.actual_vendor_cost.scale, "currency":r.receipt.actual_vendor_cost.currency.to_string()});
        let provider_actual_cost = (r.receipt.cost_basis == hubu_core::spend::SettlementCostBasis::ProviderReported)
            .then_some(settlement_amount.clone());
        json!({"settlement_id":r.settlement_id,
        "created_at":r.created_at.to_rfc3339(),
        "authorized_max":money(r.authorized_max,r.currency),
        "budget_charge":money(r.budget_charge,r.currency),
        "released_amount":money(r.released_amount,r.currency),
        "overrun_amount":money(r.overrun_amount,r.currency),

        "cost_basis":r.receipt.cost_basis,
        "settlement_amount":settlement_amount,
        "provider_actual_cost":provider_actual_cost,
        "actual_vendor_cost":{"amount":r.receipt.actual_vendor_cost.amount.to_string(),
        "scale":r.receipt.actual_vendor_cost.scale,
        "currency":r.receipt.actual_vendor_cost.currency.to_string()},



        "currency":r.currency.to_string(),
        "provider_request_reference":reference(Some(&r.receipt.provider_request_id)),
        "artifact_reference":reference(Some(&r.receipt.artifact_reference)),
        "price_model_reference":reference(Some(&r.receipt.price_model_snapshot.to_string()))})
    });
    Ok(json!({"id":decision.id,
        "authorization_id":decision.id,
        "decision_id":decision.id,
        "created_at":decision.created_at.to_rfc3339(),
        "revision":decision.revision,
        "agent_id":agent,
        "account_id":account,
        "decision":data.authorization_outcomes.get(&decision.id).map(|outcome|match outcome {SpendAuthorizationDecision::Allowed=>"allow",SpendAuthorizationDecision::PendingApproval=>"needs_approval",SpendAuthorizationDecision::Denied=>"deny"}),
        "policy_decision":effect_name(decision.evaluation.decision),
        "status":status,
        "session_id":decision.session_id,
        "release_reason":data.void_reasons.get(&decision.id),
        "authorized_max":money(decision.request.amount,decision.request.currency),

        "currency":decision.request.currency.to_string(),
        "provider":provider.as_ref().map(|p|&p["provider"]),
        "billing_merchant":provider.as_ref().map(|p|&p["billing_merchant"]),
        "budget_hold":hold.map(|h|json!({"id":h.id,
        "budget_id":public_budget_id(&h.budget_id),
        "budget_version_id":public_budget_version_id(&h.budget_version_id),
        "amount":money(h.amount,h.currency),

        "currency":h.currency.to_string(),
        "status":effective_hold_status(h,now),
        "expires_at":h.expires_at.to_rfc3339()})),
        "claim":claim.map(|c|json!({"id":c.id,
        "status":match c.status {SpendExecutorClaimStatus::Claimed=>"claimed",SpendExecutorClaimStatus::Settled=>"settled",SpendExecutorClaimStatus::Released=>"released"},
        "claimed_at":c.claimed_at.to_rfc3339(),
        "expires_at":c.expires_at.to_rfc3339(),
        "finalized_at":c.finalized_at.map(|t|t.to_rfc3339()),
        "reconciliation_required":c.status==SpendExecutorClaimStatus::Claimed && c.expires_at<=now,
        "reconciled_at":c.reconciled_at.map(|t|t.to_rfc3339()),
        "reconciliation_outcome":c.reconciled_at.map(|_|match c.status {SpendExecutorClaimStatus::Settled=>"vendor_billed",SpendExecutorClaimStatus::Released=>"vendor_did_not_bill",SpendExecutorClaimStatus::Claimed=>"pending"}),
        "lease_profile_reference":reference(Some(&c.lease_profile)),
        "reconciliation_evidence_reference":reference(c.reconciliation_evidence.as_deref()),
        "provider_reference":reference(c.provider_reference.as_deref())})),
        "receipt":receipt,
        "ledger_transaction_ids":transactions,
        "purpose_reference":reference(Some(&decision.request.reason)),
        "task_reference":reference(decision.request.task_id.as_deref()),
        "raw_evidence_redacted":true}))
}

/// Reject corrupted correction cycles and per-chain charge overflow. The
/// totals are validation state only; history returns each recorded exact delta.
fn validate_charge_chains(data: &HistorySnapshot) -> Result<()> {
    let by_id: HashMap<_, _> = data.transactions.iter().map(|t| (&t.id, t)).collect();
    let mut totals = HashMap::new();
    for record in &data.transactions {
        // Walk back to the first posting whose total is known (or the root),
        // then fill the totals forward.
        let mut path = Vec::new();
        let mut current = Some(record);
        while let Some(posting) = current {
            if totals.contains_key(&posting.id) {
                break;
            }
            if path.len() > data.transactions.len() {
                return Err(anyhow!("ledger correction chain does not terminate"));
            }
            path.push(posting);
            current = posting
                .metadata
                .as_ref()
                .and_then(|meta| meta.previous_transaction_id.as_ref())
                .and_then(|id| by_id.get(id).copied());
        }
        let mut running: i64 = current.map_or(0, |known| totals[&known.id]);
        for posting in path.into_iter().rev() {
            let own = posting
                .metadata
                .as_ref()
                .map(|meta| meta.budget_charge_units())
                .transpose()?
                .flatten()
                .unwrap_or(0);
            running = running
                .checked_add(own)
                .ok_or_else(|| anyhow!("budget charge total overflow"))?;
            totals.insert(posting.id.clone(), running);
        }
    }
    Ok(())
}

/// An exact money object for history responses (see `MoneyHttpResponse`).
fn money(amount: Amount, currency: Currency) -> Value {
    to_json(MoneyHttpResponse::new(amount, currency))
}

pub(super) fn authorization_records(
    request: &HttpRequest,
    scope: &ReadScope,
    state: &ServerState,
    show: bool,
) -> Result<Value> {
    let allowed = if show {
        vec!["authorization_id", "agent_id", "operation_key"]
    } else {
        vec![
            "agent_id",
            "account_id",
            "session_id",
            "status",
            "limit",
            "cursor",
        ]
    };
    let query = query(request, &allowed)?;
    if show
        && !((query.len() == 1 && query.contains_key("authorization_id"))
            || (query.len() == 2
                && query.contains_key("agent_id")
                && query.contains_key("operation_key")))
    {
        return Err(anyhow!(
            "authorization record lookup requires authorization_id or agent_id plus operation_key"
        ));
    }
    if let Some(status) = query.get("status") {
        if ![
            "authorized",
            "needs_approval",
            "unknown",
            "claimed",
            "settled",
            "released",
            "expired",
            "reconciliation_required",
        ]
        .contains(&status.as_str())
        {
            return Err(anyhow!("unknown authorization record status"));
        }
    }
    let user = scope.user_context(state)?;
    let scoped_show = show && matches!(scope, ReadScope::Account { .. });
    let selected = selection(&query, &user, scope, state).map_err(|error| {
        if scoped_show && error.is::<UnknownPublicAgent>() {
            AuthorizationNotFound.into()
        } else {
            error
        }
    })?;
    let data = snapshot(state, scope, &user)?;
    let now = Utc::now();
    // An operation's latest authorization is its discovery row. Explicit public
    // decision IDs can still inspect an earlier non-denied revision.
    let mut latest: HashMap<(AgentId, String), &SpendDecisionRecord> = HashMap::new();
    for decision in &data.decisions {
        let key = (
            decision.request.agent_id.clone(),
            decision.operation_key.clone(),
        );
        if latest
            .get(&key)
            .is_none_or(|previous| previous.revision < decision.revision)
        {
            latest.insert(key, decision);
        }
    }
    let candidates: Vec<_> = if query.contains_key("authorization_id") {
        data.decisions.iter().collect()
    } else {
        latest.into_values().collect()
    };
    let records = candidates
        .into_iter()
        .filter(|d| owned_decision(d, &data) && selected.matches_session(d.session_id.as_deref()))
        .filter(|d| {
            data.authorization_outcomes.get(&d.id) != Some(&SpendAuthorizationDecision::Denied)
        })
        .filter(|d| {
            selected
                .agent
                .as_ref()
                .is_none_or(|a| &d.request.agent_id == a)
                && selected
                    .account
                    .as_ref()
                    .is_none_or(|a| &d.request.agent_account_id == a)
        })
        .filter(|d| {
            query
                .get("authorization_id")
                .is_none_or(|id| d.id.to_string() == *id)
                && query
                    .get("operation_key")
                    .is_none_or(|key| &d.operation_key == key)
        })
        .map(|d| authorization_record(d, &data, state, now))
        .collect::<Result<Vec<_>>>()?;
    if show {
        return match records.as_slice() {
            [record] => Ok(json!({"schema_version":VERSION,
        "authorization_record":record})),
            _ if scoped_show => Err(AuthorizationNotFound.into()),
            _ => Err(anyhow!("unknown owned authorization record")),
        };
    }
    let records = records
        .into_iter()
        .filter(|r| {
            query
                .get("status")
                .is_none_or(|s| r["status"].as_str() == Some(s))
        })
        .collect();
    let (authorization_records, next_cursor) = page(
        records,
        &query,
        &user.user_id,
        scope,
        "authorization_records",
    )?;
    Ok(json!({"schema_version":VERSION,
        "authorization_records":authorization_records,
        "next_cursor":next_cursor}))
}

/// Demo-sized read-only projection. Unlike authorization discovery, denials
/// are intentional here; raw request content and capabilities remain private.
pub(super) fn watch(
    request: &HttpRequest,
    scope: &ReadScope,
    state: &ServerState,
) -> Result<Value> {
    let query = query(request, &["currency"])?;
    let currency = query
        .get("currency")
        .map(String::as_str)
        .unwrap_or("usd")
        .to_ascii_lowercase();
    let _: Currency = currency.parse()?;
    let user = scope.user_context(state)?;
    let mut data = snapshot(state, scope, &user)?;
    let agents = list_agents_for_scope(state, scope, false)?.agents;
    let now = Utc::now();
    // Project automatic expiry without housekeeping writes. Claimed holds stay
    // frozen, even after expiry: provider billing uncertainty needs resolution.
    for balance in &mut data.balances {
        let expired = data
            .holds
            .iter()
            .filter(|h| {
                h.budget_id == balance.budget_id
                    && matches!(h.status, BudgetHoldStatus::Frozen)
                    && h.expires_at <= now
            })
            .try_fold(Amount::ZERO, |sum, h| {
                sum.checked_add(h.amount)
                    .ok_or_else(|| anyhow!("WATCH expired hold total overflow"))
            })?;
        balance.frozen_amount = balance
            .frozen_amount
            .checked_sub(expired)
            .filter(|v| !v.is_negative())
            .ok_or_else(|| anyhow!("WATCH frozen balance inconsistent with expired holds"))?;
        balance.remaining_amount = balance
            .remaining_amount
            .checked_add(expired)
            .ok_or_else(|| anyhow!("WATCH available balance overflow"))?;
    }
    let mut rows = Vec::new();
    let mut candidates = Vec::new();
    for agent in agents {
        let internal = resolve_agent_id_for_user(&agent.agent_id, &user, state)?;
        let budgets: Vec<_> = data
            .budgets
            .iter()
            .filter(|b| {
                b.agent_id == internal
                    && b.currency.to_string() == currency
                    && b.administrative_state.as_str() == "active"
                    && b.period.contains(now)
            })
            .filter_map(|b| {
                data.balances
                    .iter()
                    .find(|v| v.budget_id == b.id)
                    .map(|v| (b, v))
            })
            .collect();
        let mut latest = HashMap::new();
        for d in data.decisions.iter().filter(|d| {
            d.request.agent_id == internal
                && d.request.currency.to_string() == currency
                && owned_decision(d, &data)
        }) {
            let previous = latest.entry(&d.operation_key).or_insert(d);
            if previous.revision < d.revision {
                *previous = d;
            }
        }
        let pending = latest.values().any(|d| {
            data.authorization_outcomes.get(&d.id)
                == Some(&SpendAuthorizationDecision::PendingApproval)
        });
        let newest = latest
            .values()
            .max_by_key(|d| (d.created_at, d.id.to_string()))
            .copied();
        // Show the operation's actual allocation so a separate tighter cap
        // cannot hide its reservation. Otherwise choose the tightest current cap.
        // Neither overlapping allocations nor different currencies are additive.
        let operation_budget = newest
            .and_then(|d| data.holds.iter().find(|h| h.spend_decision_id == d.id))
            .and_then(|h| budgets.iter().find(|(b, _)| b.id == h.budget_id));
        let selected = operation_budget.or_else(|| {
            budgets
                .iter()
                .min_by_key(|(b, v)| (v.remaining_amount, b.id.to_string()))
        });
        let blocked = newest.is_some_and(|d| {
            data.authorization_outcomes.get(&d.id) == Some(&SpendAuthorizationDecision::Denied)
        });
        candidates.extend(
            latest
                .values()
                .map(|d| (*d, agent.agent_id.clone(), agent.display_name.clone())),
        );
        rows.push(json!({"agent_id":agent.agent_id, "name":agent.display_name,
            "currency":currency, "budget_id":selected.map(|(b,_)|public_budget_id(&b.id)),
            "budget_count":budgets.len(), "budget_selection":if operation_budget.is_some() {"operation"} else {"tightest"},
            "limit":selected.and_then(|(b,_)|data.current_budget_versions.iter().find(|v|v.id==b.current_version_id).map(|v|money(v.amount_limit,b.currency))),
            "available":selected.map(|(b,v)|money(v.remaining_amount,b.currency)),
            "frozen":selected.map(|(b,v)|money(v.frozen_amount,b.currency)),
            "consumed":selected.map(|(b,v)|money(v.consumed_amount,b.currency)),




            "state":if pending {"APPROVAL"} else if blocked || selected.is_none() || agent.status != "active" || agent.account_status != "active" {"BLOCKED"} else {"ALLOW"}}));
    }
    rows.sort_by_key(|row| row["agent_id"].as_str().unwrap_or_default().to_owned());
    // Expanding an authorization record scans holds, receipts and ledger rows,
    // so only the ten newest decisions across all agents are expanded per poll.
    candidates.sort_by_key(|(d, _, _)| std::cmp::Reverse((d.created_at, d.id.to_string())));
    candidates.truncate(10);
    let mut recent_events = Vec::new();
    for (d, agent_id, agent_name) in candidates {
        let record = authorization_record(d, &data, state, now)?;
        let budget_denial = data.authorization_outcomes.get(&d.id)
            == Some(&SpendAuthorizationDecision::Denied)
            && d.evaluation.decision == Effect::Allow;
        let rules: Vec<_> = d
            .evaluation
            .rule_results
            .iter()
            .filter(|r| !budget_denial && r.matched && r.effect == Some(d.evaluation.decision))
            .map(|r| r.rule_id.clone())
            .collect();
        recent_events.push(json!({"id":d.id, "created_at":d.created_at.to_rfc3339(),
            "agent_id":agent_id, "agent_name":agent_name,
            "denial_kind":if budget_denial {Some("budget")} else if data.authorization_outcomes.get(&d.id) == Some(&SpendAuthorizationDecision::Denied) {Some("policy")} else {None},
            "provider":record["provider"], "rule_ids":rules,
            "status":record["status"], "currency":record["currency"],
            "release_reason":record["release_reason"],
            "reserved":record["budget_hold"]["amount"],
            "requested":money(d.request.amount,d.request.currency),
            "budget_charge":record["receipt"]["budget_charge"],


            "settled_cost":record["receipt"]["settlement_amount"],
            "cost_basis":record["receipt"]["cost_basis"],
            "provider_actual_cost":record["receipt"]["provider_actual_cost"]}));
    }
    sort_watch_events(&mut recent_events);
    Ok(
        json!({"schema_version":"hubu-watch-v1", "observed_at":now.to_rfc3339(), "currency":currency, "rows":rows, "recent_events":recent_events}),
    )
}

fn sort_watch_events(events: &mut [Value]) {
    events.sort_by_key(|e| {
        std::cmp::Reverse((
            DateTime::parse_from_rfc3339(e["created_at"].as_str().unwrap_or_default()).ok(),
            e["id"].as_str().unwrap_or_default().to_owned(),
        ))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn watch_events_sort_instant_then_id_not_timestamp_spelling() {
        let mut events = vec![
            json!({"id":"z","created_at":"2026-10-08T00:00:00Z"}),
            json!({"id":"a","created_at":"2026-10-08T00:00:00.001Z"}),
            json!({"id":"b","created_at":"2026-10-07T17:00:00.001-07:00"}),
        ];
        sort_watch_events(&mut events);
        assert_eq!(
            events
                .iter()
                .map(|e| e["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["b", "a", "z"]
        );
    }
    #[test]
    fn keyset_pages_bind_owner_filters_and_handle_ties_and_newer_rows() {
        let owner = UserId::new();
        let rows = vec![
            json!({"id":"a",
        "created_at":"2026-09-22T00:00:00Z"}),
            json!({"id":"b",
        "created_at":"2026-09-22T00:00:00Z"}),
            json!({"id":"c",
        "created_at":"2026-09-21T00:00:00Z"}),
        ];
        let mut query = BTreeMap::from([
            ("limit".into(), "1".into()),
            ("agent_id".into(), "agent".into()),
        ]);
        let (first, cursor) =
            page(rows.clone(), &query, &owner, &ReadScope::Owner, "ledger").unwrap();
        assert_eq!(first[0]["id"], "b");
        query.insert("cursor".into(), cursor.unwrap());
        let mut newer = rows.clone();
        newer.push(json!({"id":"new",
        "created_at":"2026-09-23T00:00:00Z"}));
        let (second, cursor) = page(newer, &query, &owner, &ReadScope::Owner, "ledger").unwrap();
        assert_eq!(second[0]["id"], "a");
        assert!(page(
            rows.clone(),
            &query,
            &UserId::new(),
            &ReadScope::Owner,
            "ledger"
        )
        .is_err());
        assert!(page(
            rows.clone(),
            &query,
            &owner,
            &ReadScope::Owner,
            "authorization_records"
        )
        .is_err());
        let mut changed = query.clone();
        changed.insert("agent_id".into(), "other".into());
        assert!(page(rows.clone(), &changed, &owner, &ReadScope::Owner, "ledger").is_err());
        query.insert("cursor".into(), cursor.unwrap());
        let (last, cursor) = page(rows, &query, &owner, &ReadScope::Owner, "ledger").unwrap();
        assert_eq!(last[0]["id"], "c");
        assert!(cursor.is_none());
        assert!(unhex("☃").is_err());
        assert!(unhex("zz").is_err());
    }
    #[test]
    fn fractional_second_and_timezone_spelling_do_not_change_page_order() {
        let rows = vec![
            json!({"id":"zero","created_at":"2026-09-22T00:00:00Z"}),
            json!({"id":"half","created_at":"2026-09-22T00:00:00.5+00:00"}),
            json!({"id":"quarter","created_at":"2026-09-21T17:00:00.250-07:00"}),
        ];
        let owner = UserId::new();
        let mut query = BTreeMap::from([("limit".into(), "1".into())]);
        let (first, cursor) =
            page(rows.clone(), &query, &owner, &ReadScope::Owner, "ledger").unwrap();
        assert_eq!(first[0]["id"], "half");
        query.insert("cursor".into(), cursor.unwrap());
        let (second, cursor) =
            page(rows.clone(), &query, &owner, &ReadScope::Owner, "ledger").unwrap();
        assert_eq!(second[0]["id"], "quarter");
        query.insert("cursor".into(), cursor.unwrap());
        let (last, cursor) = page(rows, &query, &owner, &ReadScope::Owner, "ledger").unwrap();
        assert_eq!(last[0]["id"], "zero");
        assert!(cursor.is_none());
    }
}
