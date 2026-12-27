//! Server requests stay open through disconnects, until Codex resolves them.
use super::{events, server::Client};
use crate::{questions, state::now_ms};
use protocol::{About, Answer, Choice, Question, QuestionOutcome};
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

const COMMAND: &str = "item/commandExecution/requestApproval";
const FILE: &str = "item/fileChange/requestApproval";
pub const FORM: &str = "mcpServer/elicitation/request";
const INPUT: &str = "item/tool/requestUserInput";

pub(super) fn supported(method: &Value) -> bool {
    matches!(method.as_str(), Some(COMMAND | FILE | INPUT | FORM))
}

struct Pending {
    form: Option<crate::mcp::Form>,
    persistent: Option<Value>,
    request: Value,
    // Cockpit keys each answer by question text. Codex wants its own ids back.
    fields: Vec<(String, String)>,
    outcome: Option<QuestionOutcome>,
}

#[derive(Default)]
pub(crate) struct Requests {
    open: HashMap<String, Pending>,
    changes: HashMap<String, Value>,
}

fn proposed_prefix(params: &Value) -> Option<Value> {
    let prefix = params["proposedExecpolicyAmendment"].as_array()?;
    if prefix.is_empty()
        || prefix
            .iter()
            .any(|word| word.as_str().is_none_or(str::is_empty))
    {
        return None;
    }
    let decision = json!({"acceptWithExecpolicyAmendment":{"execpolicy_amendment":prefix}});
    let available = &params["availableDecisions"];
    (available.is_null() || available.as_array()?.contains(&decision)).then_some(decision)
}

impl Requests {
    pub(super) fn item(&mut self, method: &str, item: &Value) {
        if item["type"] != "fileChange" {
            return;
        }
        let Some(id) = item["id"].as_str() else {
            return;
        };
        match method {
            "item/started" => {
                self.changes.insert(id.into(), item["changes"].clone());
            }
            "item/completed" => {
                self.changes.remove(id);
            }
            _ => {}
        }
    }

    pub(super) fn ask(&mut self, message: &Value, session: Uuid, folder: &str) -> Option<Question> {
        let request = &message["id"];
        if !(request.is_string() || request.is_i64())
            || self.open.values().any(|p| p.request == *request)
        {
            return None;
        }
        let params = &message["params"];
        let mut form = None;
        let item = if message["method"] == FORM {
            ""
        } else {
            params["itemId"].as_str()?
        };
        let mut fields = Vec::new();
        let about = match message["method"].as_str()? {
            FORM => {
                let parsed = crate::mcp::Form::parse(
                    params["serverName"].as_str()?,
                    params["message"].as_str()?,
                    params["mode"].as_str()?,
                    &params["requestedSchema"],
                )?;
                let about = parsed.show();
                form = Some(parsed);
                about
            }
            INPUT => {
                let mut questions = Vec::new();
                for q in params["questions"].as_array()? {
                    let key = q["id"].as_str()?;
                    if key.is_empty()
                        || q["isSecret"] == true
                        || fields.iter().any(|(_, id)| id == key)
                    {
                        return None;
                    }
                    let mut data = q.clone();
                    if data["options"].is_null() {
                        data["options"] = json!([])
                    }
                    let mut choice: Choice = serde_json::from_value(data).ok()?;
                    choice.mcp = false;
                    choice.optional = false;
                    choice.fixed = false;
                    if choice.question.trim().is_empty()
                        || fields.iter().any(|(text, _)| text == &choice.question)
                    {
                        return None;
                    }
                    fields.push((choice.question.clone(), key.to_owned()));
                    questions.push(choice);
                }
                if questions.is_empty() {
                    return None;
                }
                About::Choices { questions }
            }
            method @ (COMMAND | FILE) => {
                let mut input = params.as_object()?.clone();
                input.retain(|k, v| {
                    !v.is_null()
                        && !matches!(
                            k.as_str(),
                            "itemId"
                                | "threadId"
                                | "turnId"
                                | "startedAtMs"
                                | "approvalId"
                                | "reason"
                                | "commandActions"
                        )
                });
                let mut reason = params["reason"].as_str().map(str::to_owned);
                let name = if method == COMMAND {
                    if let Some(command) = params["command"].as_str() {
                        input.insert("command".into(), json!(events::command(command)));
                    } else if params["networkApprovalContext"].is_null() {
                        return None;
                    }
                    "Bash"
                } else {
                    if let Some(changes) = self.changes.get(item) {
                        input.insert("changes".into(), changes.clone());
                    }
                    if let Some(root) = params["grantRoot"].as_str() {
                        reason = Some(format!(
                            "Allow writes under {root} for the rest of this session? {}",
                            reason.unwrap_or_default()
                        ));
                    } else if !input.contains_key("changes") {
                        reason = Some(format!(
                            "Codex supplied no diff. {}",
                            reason.unwrap_or_default()
                        ));
                    }
                    "FileChange"
                };
                questions::about(name.into(), Value::Object(input), None, reason)
            }
            _ => return None,
        };
        let persistent =
            if message["method"] == COMMAND && matches!(about, About::Tool { is_cut: false, .. }) {
                proposed_prefix(params)
            } else {
                None
            };
        let save_rule = persistent.as_ref().map(|rule|format!("Allow commands starting with {} in $CODEX_HOME/rules/default.rules for all projects",rule["acceptWithExecpolicyAmendment"]["execpolicy_amendment"]));
        let id = Uuid::new_v4().to_string();
        self.open.insert(
            id.clone(),
            Pending {
                form,
                persistent,
                request: request.clone(),
                fields,
                outcome: None,
            },
        );
        Some(Question {
            save_rule,
            id,
            session_id: session.to_string(),
            folder: folder.to_owned(),
            asked_at_ms: now_ms(),
            tool_use_id: (!item.is_empty()).then(|| item.to_owned()),
            agent: None,
            elsewhere: None,
            about,
        })
    }

    pub(super) async fn answer(
        &mut self,
        client: &Client,
        id: &str,
        answer: Answer,
    ) -> Result<(), String> {
        let pending = self
            .open
            .get_mut(id)
            .filter(|p| p.outcome.is_none())
            .ok_or(questions::NOT_OPEN)?;
        let approval = pending.fields.is_empty();
        let (outcome, result) = if let Some(form) = &pending.form {
            form.answer(answer)?
        } else {
            match answer {
                Answer::AllowAlways => {
                    let decision = pending
                        .persistent
                        .as_ref()
                        .ok_or("No matching rule was offered")?;
                    (QuestionOutcome::Allowed, json!({"decision":decision}))
                }
                Answer::Deny { .. } => (
                    QuestionOutcome::Denied,
                    if approval {
                        json!({"decision":"decline"})
                    } else {
                        json!({"answers":{}})
                    },
                ),
                Answer::Allow { answers } => {
                    questions::check_length(answers.values().map(String::len).sum())?;
                    let mut values = json!({});
                    for (text, key) in &pending.fields {
                        let Some(answer) = answers.get(text).filter(|s| !s.trim().is_empty())
                        else {
                            return Err("Answer each Codex question".into());
                        };
                        values[key] = json!({"answers":[answer]});
                    }
                    if answers
                        .keys()
                        .any(|text| !pending.fields.iter().any(|(q, _)| q == text))
                    {
                        return Err("Unexpected answer for Codex".into());
                    }
                    (
                        QuestionOutcome::Allowed,
                        if approval {
                            json!({"decision":"accept"})
                        } else {
                            json!({"answers":values})
                        },
                    )
                }
            }
        };
        client
            .reply(json!({"id":pending.request,"result":result}))
            .await?;
        pending.outcome = Some(outcome);
        Ok(())
    }

    pub(super) fn resolve(&mut self, request: &Value) -> Option<(String, QuestionOutcome)> {
        let id = self
            .open
            .iter()
            .find(|(_, p)| p.request == *request)?
            .0
            .clone();
        let pending = self.open.remove(&id)?;
        Some((id, pending.outcome.unwrap_or(QuestionOutcome::Withdrawn)))
    }

    pub(crate) fn finish(&mut self) -> Vec<(String, QuestionOutcome)> {
        self.open
            .drain()
            .map(|(id, p)| (id, p.outcome.unwrap_or(QuestionOutcome::Withdrawn)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_or_ambiguous_answers_are_never_requested() {
        let mut requests = Requests::default();
        let question = json!({"id":"key","question":"Which?"});
        for questions in [
            json!([{"id":"key","question":"Which?","isSecret":true}]),
            json!([question,{"id":"other","question":"Which?"}]),
            json!([question,{"id":"key","question":"What?"}]),
            json!([]),
        ] {
            let message =
                json!({"id":1,"method":INPUT,"params":{"itemId":"item","questions":questions}});
            assert!(requests.ask(&message, Uuid::nil(), "app").is_none());
            assert!(requests.open.is_empty());
        }
    }
}
