use super::server::Client;
use crate::{
    routes::{Reply, bad_request},
    state::{Shared, now_ms},
};
use axum::{Json, extract::State};
use protocol::{CodexModel, UsageSnapshot, UsageWindow};
use serde_json::{Value, json};

pub async fn models(State(state): State<Shared>) -> Reply<Vec<CodexModel>> {
    let client = state
        .codex
        .connect(&state)
        .await
        .map_err(|e| bad_request(&e))?;
    list(&client).await.map(Json).map_err(|e| bad_request(&e))
}

pub(super) async fn list(client: &Client) -> Result<Vec<CodexModel>, String> {
    let mut models = Vec::new();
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
            models.push(CodexModel {
                value: value.into(),
                label: model["displayName"].as_str().unwrap_or(value).into(),
                efforts,
                default_effort: model["defaultReasoningEffort"].as_str().map(str::to_owned),
                fast: model["serviceTiers"]
                    .as_array()
                    .is_some_and(|tiers| tiers.iter().any(|tier| tier["id"] == "fast")),
                is_default: model["isDefault"] == true,
            });
        }
        if !page["nextCursor"].is_string() || page["nextCursor"] == cursor {
            return Ok(models);
        }
        cursor = page["nextCursor"].clone();
    }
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
    Ok(Json(limits(&data["rateLimits"]).unwrap_or_default()))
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
