use super::server::Client;
use crate::{
    routes::{Reply, bad_request},
    state::{Shared, now_ms},
};
use axum::{Json, extract::State};
use protocol::{CodexModel, UsageSnapshot, UsageWindow};
use serde_json::{Value, json};
use std::collections::HashMap;

pub async fn models(State(state): State<Shared>) -> Reply<Vec<CodexModel>> {
    let client = state
        .codex
        .connect(&state)
        .await
        .map_err(|e| bad_request(&e))?;
    list(&client)
        .await
        .map(|catalog| Json(catalog.models))
        .map_err(|e| bad_request(&e))
}

#[derive(Default)]
pub(super) struct Catalog {
    pub models: Vec<CodexModel>,
    // Only expose the switch to the page. Resolve its wire id again at turn start.
    pub fast_tiers: HashMap<String, &'static str>,
}

fn fast_tier(model: &Value) -> Option<&'static str> {
    // Codex 0.180.0 lists Fast as "priority" even when the legacy list says "fast".
    if let Some(tiers) = model["serviceTiers"].as_array().filter(|t| !t.is_empty()) {
        return ["priority", "fast"]
            .into_iter()
            .find(|id| tiers.iter().any(|tier| tier["id"] == *id));
    }
    model["additionalSpeedTiers"]
        .as_array()?
        .iter()
        .any(|id| id == "fast")
        .then_some("fast")
}

pub(super) async fn list(client: &Client) -> Result<Catalog, String> {
    let mut catalog = Catalog::default();
    let mut cursor = Value::Null;
    loop {
        let page = client
            .call("model/list", json!({"cursor":cursor,"includeHidden":false}))
            .await?;
        for model in page["data"].as_array().ok_or("Cannot read Codex models")? {
            if model["hidden"] == true {
                continue;
            }
            let Some(value) = model["model"].as_str().or_else(|| model["id"].as_str()) else {
                continue;
            };
            let efforts = model["supportedReasoningEfforts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e["reasoningEffort"].as_str().map(str::to_owned))
                .collect();
            let tier = fast_tier(model);
            if let Some(id) = tier {
                catalog.fast_tiers.insert(value.into(), id);
            }
            catalog.models.push(CodexModel {
                value: value.into(),
                label: model["displayName"].as_str().unwrap_or(value).into(),
                efforts,
                default_effort: model["defaultReasoningEffort"].as_str().map(str::to_owned),
                fast: tier.is_some(),
                is_default: model["isDefault"] == true,
            });
        }
        if !page["nextCursor"].is_string() || page["nextCursor"] == cursor {
            return Ok(catalog);
        }
        cursor = page["nextCursor"].clone();
    }
}

#[test]
fn fast_uses_the_advertised_tier_and_excludes_ultrafast() {
    assert_eq!(
        fast_tier(&json!({"serviceTiers":[{"id":"priority","name":"Fast"}]})),
        Some("priority")
    );
    assert_eq!(
        fast_tier(&json!({"serviceTiers":[{"id":"fast"}]})),
        Some("fast")
    );
    assert_eq!(
        fast_tier(&json!({"additionalSpeedTiers":["fast"]})),
        Some("fast")
    );
    assert_eq!(
        fast_tier(&json!({"serviceTiers":[{"id":"ultrafast"}], "additionalSpeedTiers":["fast"]})),
        None
    );
    assert_eq!(fast_tier(&json!({})), None);
}

pub async fn usage(State(state): State<Shared>) -> Reply<UsageSnapshot> {
    let client = state
        .codex
        .connect(&state)
        .await
        .map_err(|e| bad_request(&e))?;
    let data = client
        .call("account/rateLimits/read", json!({}))
        .await
        .map_err(|e| bad_request(&e))?;
    let snapshot = limits(&data["rateLimits"]).unwrap_or_default();
    state
        .brain
        .usage
        .report_limits(protocol::UsageProvider::Codex, &snapshot);
    crate::brain::board::wake(&state);
    Ok(Json(snapshot))
}

pub(super) fn limits(data: &Value) -> Option<UsageSnapshot> {
    // Other buckets (e.g. code review) must not replace chat limits.
    if data["limitId"].as_str().is_some_and(|id| id != "codex") {
        return None;
    }
    let mut snapshot = UsageSnapshot::default();
    for window in [&data["primary"], &data["secondary"]] {
        let Some(used_percent) = window["usedPercent"].as_f64() else {
            continue;
        };
        let value = Some(UsageWindow {
            used_percent,
            resets_at_ms: window["resetsAt"]
                .as_u64()
                .and_then(|s| s.checked_mul(1000)),
        });
        match window["windowDurationMins"].as_u64() {
            Some(300) => snapshot.five_hour = value,
            Some(10080) => snapshot.seven_day = value,
            _ => continue,
        }
        snapshot.updated_at_ms = Some(now_ms());
    }
    Some(snapshot)
}
