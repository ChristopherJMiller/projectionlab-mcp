//! Plan-level account settings (`plan.accounts.events`, kind "account").
//!
//! Each plan account event links to a Current Finances account via `accountId`.
//! A balance can live in up to three places:
//!   1. the plan account event itself,
//!   2. the plan's own `startingConditions.accounts[accountId]` (custom plans only),
//!   3. the global Current Finances account.
//!
//! `update` writes shared fields through to all of them so simulations and the
//! dashboard agree. Current Finances value edits go through updateAccountValues,
//! which also records account history.

use crate::sync::SyncManager;
use serde_json::{json, Map as JsonMap, Value as JsonValue};

use super::accounts::VALUE_FIELDS;
use super::doc::{self, anyhow_err, err, ok_json, ToolResult};
use super::params::*;

/// Fields shared between a plan account event and its Current Finances account.
const SHARED_ACCOUNT_FIELDS: &[&str] = &["balance", "costBasis", "name", "icon", "owner"];

const SUMMARY_FIELDS: &[&str] = &[
    "accountId",
    "owner",
    "balance",
    "costBasis",
    "liquidity",
    "withdrawAge",
    "investmentGrowthType",
    "investmentGrowthRate",
    "dividendType",
    "dividendRate",
    "yearlyFee",
    "yearlyFeeType",
    "hidden",
];

pub async fn list(sync: &SyncManager, params: PlanEventsListParams) -> ToolResult {
    let data = sync.get_data().await.map_err(anyhow_err)?;
    let plan = data
        .find_plan(&params.plan_id)
        .ok_or_else(|| err(format!("Plan not found: {}", params.plan_id)))?;
    let cf = data.current_finances();

    let accounts: Vec<JsonValue> = plan
        .accounts
        .events
        .iter()
        .map(|e| {
            let mut summary = e.summary(SUMMARY_FIELDS);
            if let Some(linked) = e.get_str("accountId") {
                if let Some(cf_account) = cf.find(linked) {
                    summary["currentFinancesBalance"] = json!(cf_account.balance);
                    summary["currentFinancesArchived"] = json!(cf_account.is_archived());
                }
                if let Some(sc) = plan.starting_conditions.find(linked) {
                    summary["planStartingBalance"] = json!(sc.balance);
                }
            }
            summary
        })
        .collect();

    ok_json(&json!({
        "plan_id": plan.id,
        "plan_name": plan.name,
        "starting_conditions_type": plan.starting_conditions_type,
        "total_accounts": accounts.len(),
        "accounts": accounts,
    }))
}

/// Copy a Current Finances account into a custom plan's starting conditions.
/// ProjectionLab derives `accounts.events` from those, so on commit it creates
/// the plan account event itself, with its own defaults for the account type.
fn add_to_starting_conditions(
    raw: &mut JsonValue,
    params: &PlanAccountCreateParams,
) -> Result<(), rmcp::ErrorData> {
    let account = doc::current_finances_mut(raw)?
        .get("accounts")
        .and_then(|a| a.get(&params.account_id))
        .cloned()
        .ok_or_else(|| {
            err(format!("Current Finances account not found: {}", params.account_id))
        })?;
    if account.get("kind").and_then(JsonValue::as_str) != Some("account") {
        return Err(err(format!("{} is not an account (debts and real assets are not supported here)", params.account_id)));
    }
    if account.get("archivedOn").is_some_and(|v| !v.is_null()) {
        return Err(err(format!("Account {} is archived; unarchive it first", params.account_id)));
    }

    let plan = doc::plan_mut(raw, &params.plan_id)?;
    let existing = doc::section_events_mut(plan, "accounts")?
        .iter()
        .find(|e| e.get("accountId").and_then(JsonValue::as_str) == Some(params.account_id.as_str()))
        .and_then(|e| e.get("id"))
        .cloned();
    if let Some(id) = existing {
        return Err(err(format!("Account {} is already in this plan (plan account event {})", params.account_id, id)));
    }
    if plan.get("startingConditionsType").and_then(JsonValue::as_str) != Some("custom") {
        return Err(err("This plan starts from Current Finances, so ProjectionLab adds accounts to it automatically. Only plans with custom starting conditions need plan_accounts_create."));
    }
    plan.get_mut("startingConditions")
        .and_then(|sc| sc.get_mut("accounts"))
        .and_then(JsonValue::as_object_mut)
        .ok_or_else(|| err("Plan is missing `startingConditions.accounts`"))?
        .insert(params.account_id.clone(), account);
    Ok(())
}

pub async fn create(sync: &SyncManager, params: PlanAccountCreateParams) -> ToolResult {
    let mut raw = sync.get_raw().await.map_err(anyhow_err)?;
    add_to_starting_conditions(&mut raw, &params)?;
    let plans = doc::take_plans(&mut raw)?;
    sync.restore_plans(plans).await.map_err(anyhow_err)?;

    let mut after = sync.get_raw().await.map_err(anyhow_err)?;
    let plan = doc::plan_mut(&mut after, &params.plan_id)?;
    let event = doc::section_events_mut(plan, "accounts")?
        .iter()
        .find(|e| e.get("accountId").and_then(JsonValue::as_str) == Some(params.account_id.as_str()))
        .cloned()
        .ok_or_else(|| {
            err("ProjectionLab accepted the plan but did not add the account to it (the app may have changed; run compatibility_check).")
        })?;
    ok_json(&json!({
        "message": "Account added to the plan",
        "id": event["id"],
        "event": event,
    }))
}

pub async fn update(sync: &SyncManager, params: PlanEventUpdateParams) -> ToolResult {
    doc::reject_id_change(&params.data, &params.event_id)?;

    let shared: JsonMap<String, JsonValue> = params
        .data
        .iter()
        .filter(|(k, _)| SHARED_ACCOUNT_FIELDS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    // 1 + 2: plan account event and the plan's starting-conditions snapshot.
    let mut raw = sync.get_raw().await.map_err(anyhow_err)?;
    let plan = doc::plan_mut(&mut raw, &params.plan_id)?;
    let linked_id = {
        let events = doc::section_events_mut(plan, "accounts")?;
        let event = doc::find_by_id_mut(events, &params.event_id).ok_or_else(|| {
            err(format!("Plan account event not found: {}", params.event_id))
        })?;
        doc::merge_shallow(event, &params.data)?;
        event
            .get("accountId")
            .and_then(JsonValue::as_str)
            .map(str::to_string)
    };
    let mut snapshot_updated = false;
    if let (Some(linked), false) = (&linked_id, shared.is_empty()) {
        if let Some(sc_account) = plan
            .get_mut("startingConditions")
            .and_then(|sc| sc.get_mut("accounts"))
            .and_then(|a| a.get_mut(linked))
        {
            doc::merge_shallow(sc_account, &shared)?;
            snapshot_updated = true;
        }
    }
    let plans = doc::take_plans(&mut raw)?;
    sync.restore_plans(plans).await.map_err(anyhow_err)?;

    // 3: Current Finances.
    let mut cf_result = JsonValue::Null;
    if let (Some(linked), false) = (&linked_id, shared.is_empty()) {
        let data = sync.get_data().await.map_err(anyhow_err)?;
        match data.current_finances().find(linked) {
            None => cf_result = json!({"skipped": "linked Current Finances account not found"}),
            Some(a) if a.is_archived() => {
                cf_result = json!({"skipped": "linked Current Finances account is archived"})
            }
            Some(_) => {
                drop(data);
                let (values, fields): (JsonMap<_, _>, JsonMap<_, _>) = shared
                    .into_iter()
                    .partition(|(k, _)| VALUE_FIELDS.contains(&k.as_str()));
                if !fields.is_empty() {
                    sync.update_account(linked, JsonValue::Object(fields.clone()), true)
                        .await
                        .map_err(anyhow_err)?;
                }
                if !values.is_empty() {
                    sync.update_account_values(linked, JsonValue::Object(values.clone()))
                        .await
                        .map_err(anyhow_err)?;
                }
                cf_result = json!({"account_id": linked, "values": values, "fields": fields});
            }
        }
    }

    ok_json(&json!({
        "message": format!("Plan account event {} updated", params.event_id),
        "linked_account_id": linked_id,
        "plan_starting_conditions_updated": snapshot_updated,
        "current_finances": cf_result,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn export() -> JsonValue {
        json!({"documents": {
            "currentFinances": {"accounts": {
                "a1": {"id": "a1", "kind": "account", "type": "401k", "balance": 10, "extra": true},
                "a2": {"id": "a2", "kind": "account", "type": "savings", "balance": 5},
                "old": {"id": "old", "kind": "account", "archivedOn": "2026-01-01"},
                "d1": {"id": "d1", "kind": "debt"}
            }},
            "plans": [
                {"id": "custom", "startingConditionsType": "custom",
                 "startingConditions": {"accounts": {"a2": {"id": "a2"}}},
                 "accounts": {"events": [{"id": "e2", "accountId": "a2"}]}},
                {"id": "default", "startingConditionsType": "default", "startingConditions": {}, "accounts": {"events": []}}
            ]
        }})
    }

    fn add(raw: &mut JsonValue, plan: &str, account: &str) -> Result<(), String> {
        let params = PlanAccountCreateParams { plan_id: plan.into(), account_id: account.into() };
        add_to_starting_conditions(raw, &params).map_err(|e| e.message.to_string())
    }

    #[test]
    fn copies_the_whole_account_into_starting_conditions() {
        let mut raw = export();
        add(&mut raw, "custom", "a1").unwrap();
        let accounts = &raw["documents"]["plans"][0]["startingConditions"]["accounts"];
        assert_eq!(accounts["a1"], raw["documents"]["currentFinances"]["accounts"]["a1"]);
        assert_eq!(accounts["a2"], json!({"id": "a2"}));
    }

    #[test]
    fn refuses_accounts_that_cannot_be_added() {
        for (plan, account, why) in [
            ("custom", "a2", "already in this plan"),
            ("custom", "nope", "not found"),
            ("custom", "old", "archived"),
            ("custom", "d1", "not an account"),
            ("default", "a1", "automatically"),
        ] {
            let e = add(&mut export(), plan, account).unwrap_err();
            assert!(e.contains(why), "{plan}/{account}: {e}");
        }
    }
}
