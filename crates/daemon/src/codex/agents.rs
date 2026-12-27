//! Only subagent lifetimes and approvals reach the parent. Child text and turn
//! outcomes must never be mistaken for events of the main conversation.
use crate::{runner::Session, state::now_ms, transcript::OpenTask};
use protocol::{TaskInfo, TaskKind, TaskState};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use tokio::sync::mpsc::UnboundedSender;

type Streams = HashMap<String, UnboundedSender<Value>>;

#[derive(Default)]
pub(super) struct Children(Streams);

pub(super) fn parent(info: &Value) -> Option<&str> {
    info["parentThreadId"]
        .as_str()
        .or_else(|| info["source"]["subAgent"]["thread_spawn"]["parent_thread_id"].as_str())
}

impl Children {
    pub fn prune(&mut self) {
        self.0.retain(|_, tx| !tx.is_closed());
    }

    pub fn route(&mut self, streams: &Streams, msg: &Value) -> Option<UnboundedSender<Value>> {
        let method = msg["method"].as_str()?;
        let p = &msg["params"];
        if method == "thread/started" {
            let info = &p["thread"];
            let parent = parent(info)?;
            let tx = streams.get(parent).or_else(|| self.0.get(parent))?.clone();
            let id = info["id"].as_str()?;
            if id == parent {
                return None;
            }
            self.0.insert(id.into(), tx.clone());
            return Some(tx);
        }
        let id = p["threadId"].as_str()?;
        let direct = streams.get(id);
        let tx = direct.or_else(|| self.0.get(id))?.clone();
        // An item on a child can announce a grandchild before its thread starts.
        // Install the route here, before the next line from the server is read.
        if matches!(method, "item/started" | "item/completed") {
            let item = &p["item"];
            for child in receivers(item) {
                if child != id && !streams.contains_key(child) {
                    self.0.insert(child.into(), tx.clone());
                }
            }
        }
        if direct.is_some() || super::requests::supported(&msg["method"]) {
            return Some(tx);
        }
        match method {
            "thread/closed" => self.0.remove(id),
            "serverRequest/resolved"
            | "item/started"
            | "item/completed"
            | "thread/status/changed"
            | "turn/started"
            | "turn/completed" => Some(tx),
            _ => None,
        }
    }
}

/// The item envelope can complete while the reported agent is still working.
pub(super) fn activity(item: &Value) -> Option<(&str, bool)> {
    if item["type"] != "subAgentActivity" {
        return None;
    }
    let child = item["agentThreadId"].as_str().filter(|s| !s.is_empty())?;
    let running = match item["kind"].as_str()? {
        "started" | "interacted" => true,
        "interrupted" | "completed" => false,
        _ => return None,
    };
    Some((child, running))
}

pub(super) fn title(item: &Value) -> &str {
    item["agentPath"]
        .as_str()
        .and_then(|path| path.rsplit('/').find(|part| !part.is_empty()))
        .or_else(|| item["prompt"].as_str().and_then(|p| p.lines().next()))
        .unwrap_or("Codex subagent")
}

fn receivers(item: &Value) -> impl Iterator<Item = &str> {
    item["receiverThreadIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| item["type"] == "collabAgentToolCall" && !id.is_empty())
        .chain(activity(item).map(|(child, _)| child))
}

/// Keep a link in the parent after the live working list disappears.
pub(super) fn spawned(item: &Value) -> impl Iterator<Item = TaskInfo> {
    receivers(item)
        .filter(|_| item["tool"] == "spawnAgent" || item["kind"] == "started")
        .map(|child| {
            let title = title(item);
            TaskInfo {
                key: child.into(),
                title: title.chars().take(120).collect(),
                kind: TaskKind::Agent,
                background: true,
                model: item["model"].as_str().map(str::to_owned),
                agent_type: None,
                state: TaskState::Unknown,
                started_at_ms: item["startedAtMs"].as_u64(),
                ended_at_ms: None,
                tool_count: 0,
                activity: None,
            }
        })
}

#[derive(Default)]
pub(super) struct Agents {
    working: BTreeMap<String, TaskInfo>,
    // A lifecycle report can identify a running child before we see its turn id.
    turns: HashMap<String, Option<String>>,
}

impl Agents {
    pub async fn turn(&self, client: &super::server::Client, child: &str) -> Option<String> {
        if let Some(turn) = self.turns.get(child)? {
            return Some(turn.clone());
        }
        // turn/started can precede the parent item that registers its route.
        // Resolve the active turn only when needed. Never guess from the parent's id.
        let params = serde_json::json!({"threadId":child,"itemsView":"notLoaded","sortDirection":"desc","limit":1});
        let page = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.call("thread/turns/list", params),
        )
        .await
        .ok()?
        .ok()?;
        let current = &page["data"][0];
        if current["status"] != "inProgress" {
            return None;
        }
        current["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }

    pub fn asker(&self, id: &str) -> Option<protocol::Asker> {
        let info = self.working.get(id)?;
        Some(protocol::Asker {
            key: Some(id.to_owned()),
            title: info.title.clone(),
            agent_type: info.agent_type.clone(),
        })
    }

    /// Steer the active turn, or start a new one on a child still attached to this run.
    /// Keep the child's existing policy and model.
    pub async fn send(
        &self,
        session: &Session,
        client: &super::server::Client,
        key: &str,
        text: String,
    ) -> Result<(), String> {
        if !crate::state::lock(&session.children).contains(key) {
            return Err("This subagent is no longer attached to the run".into());
        }
        let input = super::user_input(text, Vec::new());
        if let Some(turn) = self.turn(client, key).await {
            let response = client
                .call(
                    "turn/steer",
                    serde_json::json!({"threadId":key,"expectedTurnId":turn,"input":input}),
                )
                .await?;
            if response["turnId"] != turn {
                return Err("Codex did not confirm the subagent turn".into());
            }
        } else if !self.working.contains_key(key) {
            let response = client
                .call(
                    "turn/start",
                    serde_json::json!({"threadId":key,"input":input}),
                )
                .await?;
            if !response["turn"]["id"].is_string() {
                return Err("Codex could not restart this subagent".into());
            }
        } else {
            return Err("This subagent has not started its turn yet".into());
        }
        Ok(())
    }

    fn agent(&mut self, id: &str) -> &mut TaskInfo {
        self.working.entry(id.into()).or_insert_with(|| TaskInfo {
            key: id.into(),
            kind: TaskKind::Agent,
            title: "Codex subagent".into(),
            agent_type: None,
            model: None,
            state: TaskState::Running,
            background: true,
            activity: None,
            tool_count: 0,
            started_at_ms: Some(now_ms()),
            ended_at_ms: None,
        })
    }

    pub fn child(&mut self, session: &Session, method: &str, p: &Value) {
        if method == "thread/started" {
            let info = &p["thread"];
            let Some(id) = info["id"].as_str() else {
                return;
            };
            crate::state::lock(&session.children).insert(id.to_owned());
            let agent = self.agent(id);
            if agent.title == "Codex subagent"
                && let Some(name) = info["agentNickname"].as_str()
            {
                agent.title = name.into()
            }
            agent.agent_type = info["agentRole"].as_str().map(str::to_owned);
            if let Some(model) = info["model"].as_str() {
                agent.model = Some(model.to_owned());
            }
        } else if let Some(id) = p["threadId"].as_str() {
            if method == "thread/closed" {
                crate::state::lock(&session.children).remove(id);
            }
            if method == "turn/started" || p["status"]["type"] == "active" {
                self.agent(id);
                if let Some(turn) = p["turn"]["id"].as_str() {
                    self.turns.insert(id.into(), Some(turn.into()));
                }
            } else {
                self.turns.remove(id);
                self.working.remove(id);
            }
        }
        self.publish(session);
    }

    pub fn collaboration(&mut self, session: &Session, owner: &str, root: &str, item: &Value) {
        if let Some((id, running)) = activity(item) {
            if id == root || id == owner {
                return;
            }
            crate::state::lock(&session.children).insert(id.to_owned());
            if running {
                self.turns.entry(id.into()).or_default();
                let agent = self.agent(id);
                agent.title = title(item).chars().take(120).collect();
                if let Some(model) = item["model"].as_str() {
                    agent.model = Some(model.into());
                }
            } else {
                self.working.remove(id);
                self.turns.remove(id);
            }
            self.publish(session);
            return;
        }
        if item["type"] != "collabAgentToolCall" {
            return;
        }
        let states = &item["agentsStates"];
        let reported = states
            .as_object()
            .into_iter()
            .flat_map(|states| states.keys().map(String::as_str));
        for id in receivers(item)
            .chain(reported)
            .collect::<std::collections::BTreeSet<_>>()
        {
            if id == root || id == owner {
                continue;
            }
            let status = states[id]["status"].as_str();
            let running = match status {
                Some("running" | "pendingInit") => true,
                Some(_) => false,
                None if item["status"] == "completed"
                    && matches!(item["tool"].as_str(), Some("closeAgent" | "interruptAgent")) =>
                {
                    false
                }
                None if matches!(
                    item["tool"].as_str(),
                    Some("spawnAgent" | "resumeAgent" | "followupTask")
                ) =>
                {
                    !matches!(item["status"].as_str(), Some("failed" | "interrupted"))
                }
                None => continue,
            };
            if !running {
                self.turns.remove(id);
                self.working.remove(id);
                continue;
            }
            crate::state::lock(&session.children).insert(id.to_owned());
            let agent = self.agent(id);
            if let Some(model) = item["model"].as_str() {
                agent.model = Some(model.into())
            }
            if let Some(prompt) = item["prompt"].as_str().and_then(|p| p.lines().next()) {
                let text = prompt.chars().take(120).collect::<String>();
                if agent.title == "Codex subagent" {
                    agent.title = text
                } else if agent.title != text {
                    agent.activity = Some(text)
                }
            }
        }
        self.publish(session);
    }

    fn publish(&self, session: &Session) {
        let tasks = self
            .working
            .values()
            .cloned()
            .map(|info| OpenTask {
                id: self.turns.contains_key(&info.key).then(|| info.key.clone()),
                info,
                run_id: None,
            })
            .collect();
        session.open_tasks.send_replace(Some(tasks));
    }
}
