//! What Claude may only do once the user has said so: the requests of the CLI, which waits
//! for each of them, and the answers to them.
//!
//! Nothing here allows anything by itself. The only line that does is made by
//! [`Questions::answer`], from an answer that a client has sent. A turn that only plans is
//! refused some requests at once, so that it goes on and nobody has to.

use std::collections::{BTreeMap, HashMap};

use protocol::{
    About, Answer, Asker, Choice, Elsewhere, MAX_PROMPT_BYTES, Question, QuestionOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use uuid::Uuid;

use crate::{
    state::now_ms,
    transcript::{self, short, trim_input_to},
};

/// Larger inputs are shown in part, which the question then says.
const MAX_SHOWN: usize = 1 << 20;
const SHORT_FIELD: usize = 4 << 10;
const MAX_SHORT_FIELDS: usize = 32;

/// A `control_request` line. The CLI does nothing else in that place until it is answered.
#[derive(Debug, Deserialize)]
pub struct Request {
    pub request_id: String,
    #[serde(default)]
    request: Option<Body>,
}

impl Request {
    /// For one that is not understood. Without an answer, the CLI would wait forever.
    pub fn unreadable(request_id: String) -> Self {
        Self {
            request_id,
            request: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct Body {
    subtype: String,
    #[serde(alias = "mcpServerName", alias = "server_name", alias = "serverName")]
    mcp_server_name: Option<String>,
    mode: Option<String>,
    message: Option<String>,
    #[serde(alias = "requestedSchema")]
    requested_schema: Option<Value>,
    #[serde(alias = "permissionSuggestions")]
    permission_suggestions: Option<Value>,
    #[serde(alias = "suppressAlwaysAllowRule")]
    suppress_always_allow_rule: Option<bool>,
    tool_name: Option<String>,
    /// Exactly as it came, as this is what runs in the end.
    input: Option<Box<RawValue>>,
    description: Option<Value>,
    decision_reason: Option<Value>,
    tool_use_id: Option<String>,
    /// The id of the task of a subagent.
    agent_id: Option<String>,
}

impl Request {
    pub fn agent_id(&self) -> Option<&str> {
        self.request.as_ref()?.agent_id.as_deref()
    }
}

/// A call that waits for the user.
pub struct Call {
    pub session_id: Uuid,
    pub folder: String,
    pub tool_use_id: Option<String>,
    pub agent: Option<Asker>,
    pub elsewhere: Option<Elsewhere>,
    pub name: String,
    /// Exactly as Claude Code wrote it.
    pub input: Box<RawValue>,
    pub description: Option<String>,
    pub reason: Option<String>,
}

/// A question together with what an answer to it needs.
pub struct Asked {
    suggestion: Option<Value>,
    pub question: Question,
    input: Box<RawValue>,
}

impl Asked {
    /// `None` if the input cannot be read, so that nobody could tell what it is about.
    pub fn new(call: Call) -> Option<Self> {
        let shown = transcript::parse::<Value>(call.input.get().as_bytes()).ok()?;
        Some(Self {
            suggestion: None,
            question: Question {
                save_rule: None,
                id: Uuid::new_v4().to_string(),
                session_id: call.session_id.to_string(),
                folder: call.folder,
                asked_at_ms: now_ms(),
                tool_use_id: call.tool_use_id,
                agent: call.agent,
                elsewhere: call.elsewhere,
                about: about(call.name, shown, call.description, call.reason),
            },
            input: call.input,
        })
    }

    /// What Claude Code gets to hear, if the answer fits the question.
    pub fn settle(&self, answer: Answer) -> Result<(Reply, QuestionOutcome), String> {
        match answer {
            Answer::AllowAlways => {
                let rule = self
                    .suggestion
                    .as_ref()
                    .ok_or("No matching rule was offered")?;
                Ok((
                    Reply::Allow {
                        updated_input: Some(self.input.clone()),
                        updated_permissions: Some(vec![rule.clone()]),
                    },
                    QuestionOutcome::Allowed,
                ))
            }
            Answer::Allow { answers } => {
                let updated_input = match &self.question.about {
                    About::Choices { questions } => with_answers(&self.input, questions, answers)?,
                    _ if answers.is_empty() => self.input.clone(),
                    _ => return Err("This question can only be allowed or denied".into()),
                };
                let updated_input = Some(updated_input);
                Ok((
                    Reply::Allow {
                        updated_input,
                        updated_permissions: None,
                    },
                    QuestionOutcome::Allowed,
                ))
            }
            Answer::Deny { message } => {
                let message = message.as_deref().map(str::trim).unwrap_or_default();
                check_length(message.len())?;
                let message = denial(&self.question.about, message);
                Ok((Reply::Deny { message }, QuestionOutcome::Denied))
            }
        }
    }
}

/// Only offer matching, project-local allow rules. Never persist a mode switch,
/// extra working directory, blanket replacement or a rule supplied by the client.
fn local_rule(value: &Value, tool: &str) -> bool {
    value["type"] == "addRules"
        && value["behavior"] == "allow"
        && value["destination"] == "localSettings"
        && value["rules"]
            .as_array()
            .is_some_and(|rules| !rules.is_empty() && rules.iter().all(|r| r["toolName"] == tool))
        && value.to_string().len() <= MAX_SHOWN
}

struct Open {
    form: Option<crate::mcp::Form>,
    request_id: String,
    asked: Asked,
}

/// What an answer comes down to: the line for the CLI, and what to tell the clients.
#[derive(Debug)]
pub struct Settled {
    pub line: String,
    pub outcome: QuestionOutcome,
}

/// What a run does not ask the user, but is refused at once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Refuse {
    #[default]
    Nothing,
    /// The approval of a plan, as this turn cannot begin to edit anyway.
    Plans,
    /// Every permission. The user is not in this chat, and others wait for its reply.
    Permissions,
}

const NO_APPROVAL: &str = "Nobody approves a plan in this turn, and nothing can be changed in it. \
    Do not present the plan again. Write all of it as your reply, as only the text of your reply is read, then end the turn. \
    The work starts when the user presses Run in the task.";
const ONLY_READING: &str = "This turn only plans, so nobody is asked for permission. Go on without this, \
    with the tools that only read. If it is needed, say so in your reply, so that it becomes a step of the plan.";

/// The questions of one run.
#[derive(Default)]
pub struct Questions {
    refuse: Refuse,
    open: Vec<Open>,
    closed: HashMap<String, QuestionOutcome>,
}

impl Questions {
    pub(crate) fn new(refuse: Refuse) -> Self {
        Self {
            refuse,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// The question to show, or else the line that refuses what cannot be shown.
    pub fn ask(
        &mut self,
        request: Request,
        session_id: Uuid,
        folder: &str,
        agent: Option<Asker>,
    ) -> Result<Option<Question>, String> {
        let Request {
            request_id,
            request,
        } = request;
        // Sent again; the answer to the first one counts.
        if self.open.iter().any(|open| open.request_id == request_id) {
            return Ok(None);
        }
        let refuse = |why: &str| Err(error_line(&request_id, why));
        if let Some(body) = request.as_ref().filter(|b| b.subtype == "elicitation") {
            let Some(form) = crate::mcp::Form::parse(
                body.mcp_server_name.as_deref().unwrap_or_default(),
                body.message.as_deref().unwrap_or_default(),
                body.mode.as_deref().unwrap_or("form"),
                body.requested_schema.as_ref().unwrap_or(&Value::Null),
            ) else {
                return refuse("cockpit cannot display this MCP form");
            };
            let question = Question {
                save_rule: None,
                id: Uuid::new_v4().to_string(),
                session_id: session_id.to_string(),
                folder: folder.into(),
                asked_at_ms: now_ms(),
                tool_use_id: body.tool_use_id.clone(),
                agent,
                elsewhere: None,
                about: form.show(),
            };
            let asked = Asked {
                suggestion: None,
                question: question.clone(),
                input: RawValue::NULL.to_owned(),
            };
            self.open.push(Open {
                request_id,
                asked,
                form: Some(form),
            });
            return Ok(Some(question));
        }
        let Some(body) = request.filter(|body| body.subtype == "can_use_tool") else {
            return refuse("cockpit does not support this request");
        };
        let (Some(name), Some(input)) = (body.tool_name, body.input) else {
            return refuse("cockpit could not read this request");
        };
        let said = |text: Option<Value>| {
            let text = text?.as_str()?.trim().to_owned();
            (!text.is_empty()).then_some(text)
        };
        let asked = Asked::new(Call {
            session_id,
            folder: folder.to_owned(),
            tool_use_id: body.tool_use_id,
            agent,
            elsewhere: None,
            name,
            input,
            description: said(body.description),
            reason: said(body.decision_reason),
        });
        let Some(mut asked) = asked else {
            return refuse("cockpit could not read this request");
        };
        let refusal = match (&asked.question.about, self.refuse) {
            (_, Refuse::Nothing) | (About::Choices { .. }, _) => None,
            (about, _) if is_plan(about) => Some(NO_APPROVAL),
            (_, Refuse::Plans) => None,
            (_, Refuse::Permissions) => Some(ONLY_READING),
        };
        if let Some(message) = refusal {
            let message = message.to_owned();
            return Err(success_line(&request_id, Reply::Deny { message })
                .unwrap_or_else(|error| error_line(&request_id, &error)));
        }
        if body.suppress_always_allow_rule != Some(true)
            && let About::Tool {
                name,
                is_cut: false,
                ..
            } = &asked.question.about
            && let Some(suggestion) = body
                .permission_suggestions
                .as_ref()
                .and_then(Value::as_array)
                .and_then(|rules| rules.iter().find(|rule| local_rule(rule, name)))
        {
            asked.question.save_rule = Some(format!(
                "Allow {} in .claude/settings.local.json for this project",
                suggestion["rules"]
            ));
            asked.suggestion = Some(suggestion.clone());
        }
        let question = asked.question.clone();
        self.open.push(Open {
            request_id,
            asked,
            form: None,
        });
        Ok(Some(question))
    }

    /// Whether this answer would approve a plan, so that Claude begins to edit.
    pub fn leaves_plan(&self, id: &str, answer: &Answer) -> bool {
        !matches!(answer, Answer::Deny { .. })
            && self
                .open
                .iter()
                .any(|open| open.asked.question.id == id && is_plan(&open.asked.question.about))
    }

    /// Closes the question if the answer fits it, so that there is never a second line.
    pub fn answer(&mut self, id: &str, answer: Answer) -> Result<Settled, String> {
        let mut open = self.open.iter();
        let Some(at) = open.position(|open| open.asked.question.id == id) else {
            return Err(self.closed.get(id).map_or(NOT_OPEN, too_late).into());
        };
        let settled = settle(&self.open[at], answer)?;
        self.open.remove(at);
        self.closed.insert(id.to_owned(), settled.outcome);
        Ok(settled)
    }

    /// The CLI has given up on this request. Returns the id of its question.
    pub fn withdraw(&mut self, request_id: &str) -> Option<String> {
        let mut open = self.open.iter();
        let at = open.position(|open| open.request_id == request_id)?;
        Some(self.withdrawn(at))
    }

    /// The same for all that are open.
    pub fn withdraw_all(&mut self) -> Vec<String> {
        (0..self.open.len()).map(|_| self.withdrawn(0)).collect()
    }

    fn withdrawn(&mut self, at: usize) -> String {
        let id = self.open.remove(at).asked.question.id;
        self.closed.insert(id.clone(), QuestionOutcome::Withdrawn);
        id
    }
}

/// For a question of a run that is over, or of none at all.
pub const NOT_OPEN: &str = "There is no such question, or its run is over";

/// Why an answer to a question that is closed does not count.
pub fn too_late(outcome: &QuestionOutcome) -> &'static str {
    match outcome {
        QuestionOutcome::Allowed => "This has already been allowed",
        QuestionOutcome::Denied => "This has already been denied",
        QuestionOutcome::Withdrawn => "Nobody waits for this answer any more",
    }
}

pub(crate) fn about(
    name: String,
    input: Value,
    description: Option<String>,
    reason: Option<String>,
) -> About {
    if name == "AskUserQuestion"
        && let Some(questions) = choices(&input)
    {
        return About::Choices { questions };
    }
    if name == "ExitPlanMode"
        && let Some(plan) = input.get("plan").and_then(Value::as_str)
    {
        let fields = input.as_object().into_iter().flatten();
        let others = fields.filter(|(key, _)| *key != "plan" && *key != "planFilePath");
        let as_text = |value: &Value| {
            let text = value.as_str().map(str::to_owned);
            text.unwrap_or_else(|| value.to_string())
        };
        return About::Plan {
            plan: plan.to_owned(),
            others: others
                .map(|(key, value)| (key.clone(), as_text(value)))
                .collect(),
        };
    }
    // What is short is always there, such as the path of a file with too much in it.
    let short: Vec<(String, Value)> = match &input {
        Value::Object(fields) => {
            let short = fields.iter().filter(|(key, value)| {
                key.len()
                    + value
                        .as_str()
                        .map_or_else(|| value.to_string().len(), str::len)
                    <= SHORT_FIELD
            });
            let short = short.map(|(key, value)| (key.clone(), value.clone()));
            short.take(MAX_SHORT_FIELDS).collect()
        }
        _ => Vec::new(),
    };
    let (mut input, is_cut) = trim_input_to(input, MAX_SHOWN);
    if is_cut && let Value::Object(fields) = &mut input {
        fields.extend(short);
    }
    About::Tool {
        name,
        input,
        is_cut,
        description,
        reason,
    }
}

fn choices(input: &Value) -> Option<Vec<Choice>> {
    let mut questions = Vec::<Choice>::deserialize(input.get("questions")?).ok()?;
    for q in &mut questions {
        q.mcp = false;
        q.optional = false;
        q.fixed = false;
    }
    (!questions.is_empty()).then_some(questions)
}

/// One line about a question, for a notification.
pub fn summary(question: &Question) -> String {
    match &question.about {
        About::Tool {
            name,
            input,
            description,
            ..
        } => {
            let field = |key: &str| input.get(key).and_then(Value::as_str);
            if name == "mcp__cockpit_brain__ask_agent"
                && let Some((agent, message)) = field("agent").zip(field("message"))
            {
                return format!("Ask {}: {}", short(agent), short(message));
            }
            let detail = ["command", "file_path", "url"]
                .iter()
                .find_map(|k| field(k));
            match detail.or(description.as_deref()) {
                Some(detail) => format!("{name}: {}", short(detail)),
                None => name.clone(),
            }
        }
        About::Plan { .. } => "The plan is ready".to_owned(),
        About::Choices { questions } => questions
            .first()
            .map(|choice| short(&choice.question))
            .unwrap_or_default(),
    }
}

fn settle(open: &Open, answer: Answer) -> Result<Settled, String> {
    if let Some(form) = &open.form {
        let (outcome, reply) = form.answer(answer)?;
        return settled_line(open, reply, outcome);
    }
    let (reply, outcome) = open.asked.settle(answer)?;
    settled_line(open, reply, outcome)
}

fn settled_line(
    open: &Open,
    reply: impl Serialize,
    outcome: QuestionOutcome,
) -> Result<Settled, String> {
    Ok(Settled {
        line: success_line(&open.request_id, reply)?,
        outcome,
    })
}

fn success_line(request_id: &str, reply: impl Serialize) -> Result<String, String> {
    let response = Response {
        kind: "control_response",
        response: Success {
            subtype: "success",
            request_id,
            response: reply,
        },
    };
    let line = serde_json::to_string(&response).map_err(|e| e.to_string())?;
    Ok(line + "\n")
}

/// Whether this asks to leave plan mode.
fn is_plan(about: &About) -> bool {
    match about {
        About::Plan { .. } => true,
        About::Tool { name, .. } => name == "ExitPlanMode",
        About::Choices { .. } => false,
    }
}

/// The CLI takes the answers to its questions as a part of the input.
fn with_answers(
    input: &RawValue,
    questions: &[Choice],
    mut answers: BTreeMap<String, String>,
) -> Result<Box<RawValue>, String> {
    let mut chosen = serde_json::Map::new();
    for Choice { question, .. } in questions {
        // The same question twice has one answer.
        if chosen.contains_key(question) {
            continue;
        }
        let answer = answers.remove(question).unwrap_or_default();
        if answer.trim().is_empty() {
            return Err(format!("No answer to: {}", short(question)));
        }
        chosen.insert(question.clone(), answer.into());
    }
    if !answers.is_empty() {
        return Err("That is an answer to something Claude has not asked".into());
    }
    let mut input: Value =
        transcript::parse(input.get().as_bytes()).map_err(|error| error.to_string())?;
    check_length(
        chosen
            .values()
            .filter_map(Value::as_str)
            .map(str::len)
            .sum(),
    )?;
    input["answers"] = Value::Object(chosen);
    serde_json::value::to_raw_value(&input).map_err(|error| error.to_string())
}

pub(crate) fn check_length(bytes: usize) -> Result<(), String> {
    if bytes > MAX_PROMPT_BYTES {
        return Err("The answer is larger than 1 MB".into());
    }
    Ok(())
}

/// What Claude reads as the result of the call, in the words of the CLI itself. They matter:
/// Claude distrusts what other tool results tell it to do, and with any other wording it does
/// not follow what the user wrote.
fn denial(about: &About, instead: &str) -> String {
    const REJECTED: &str = "The user doesn't want to proceed with this tool use. The tool use \
         was rejected (eg. if it was a file edit, the new_string was NOT written to the file).";
    match (about, instead) {
        (About::Choices { .. }, "") => {
            "The user has skipped these questions. Go on with your best judgement.".to_owned()
        }
        (_, "") => format!(
            "{REJECTED} STOP what you are doing and wait for the user to tell you how to proceed."
        ),
        (_, text) => format!("{REJECTED} To tell you how to proceed, the user said:\n{text}"),
    }
}

#[derive(Serialize)]
struct Response<'a, T> {
    #[serde(rename = "type")]
    kind: &'static str,
    response: Success<'a, T>,
}

#[derive(Serialize)]
struct Success<'a, T> {
    subtype: &'static str,
    request_id: &'a str,
    response: T,
}

/// The decision in the form that Claude Code reads, from its input and from hooks alike.
#[derive(Debug, Serialize)]
#[serde(tag = "behavior", rename_all = "snake_case")]
pub enum Reply {
    Allow {
        #[serde(rename = "updatedInput", skip_serializing_if = "Option::is_none")]
        updated_input: Option<Box<RawValue>>,
        #[serde(rename = "updatedPermissions", skip_serializing_if = "Option::is_none")]
        updated_permissions: Option<Vec<Value>>,
    },
    Deny {
        message: String,
    },
}

/// Without any answer, the CLI would wait forever. It takes an error as a no.
fn error_line(request_id: &str, error: &str) -> String {
    let response = json!({"subtype": "error", "request_id": request_id, "error": error});
    format!(
        "{}\n",
        json!({"type": "control_response", "response": response})
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: &str, name: &str, input: &str) -> Request {
        let line = format!(
            r#"{{"type":"control_request","request_id":"{id}","request":{{"subtype":"can_use_tool",
            "tool_name":"{name}","input":{input},"description":"Tidy up","decision_reason":"Risky",
            "tool_use_id":"t1","agent_id":"a1","permission_suggestions":[]}}}}"#
        );
        transcript::parse(line.as_bytes()).unwrap()
    }

    fn ask(questions: &mut Questions, request: Request) -> Question {
        let asked = questions.ask(request, Uuid::from_u128(1), "app", None);
        asked.unwrap().expect("a new question")
    }

    #[test]
    fn a_turn_that_only_plans_is_refused_at_once_but_may_ask_something() {
        let plan = r##"{"plan":"# Do it"}"##;
        let choices = r#"{"questions":[{"question":"Which?","header":"H","multiSelect":false,
            "options":[{"label":"A","description":"a"},{"label":"B","description":"b"}]}]}"#;
        let refused = |refuse, name: &str, input: &str| {
            let mut questions = Questions::new(refuse);
            let asked = questions.ask(request("r1", name, input), Uuid::nil(), "app", None);
            let line = asked.err()?;
            assert!(questions.is_empty() && line.ends_with('\n'));
            let line: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(line["response"]["request_id"], "r1");
            assert_eq!(line["response"]["response"]["behavior"], "deny");
            Some(line["response"]["response"]["message"].as_str()?.to_owned())
        };
        for refuse in [Refuse::Plans, Refuse::Permissions] {
            for input in [plan, "{}"] {
                assert_eq!(refused(refuse, "ExitPlanMode", input).unwrap(), NO_APPROVAL);
            }
            assert_eq!(refused(refuse, "AskUserQuestion", choices), None);
        }
        let bash = r#"{"command":"make"}"#;
        assert_eq!(refused(Refuse::Plans, "Bash", bash), None);
        assert_eq!(
            refused(Refuse::Permissions, "Bash", bash).unwrap(),
            ONLY_READING
        );
        assert_eq!(refused(Refuse::Nothing, "ExitPlanMode", plan), None);
    }

    fn allow(answers: &[(&str, &str)]) -> Answer {
        let answers = answers.iter();
        Answer::Allow {
            answers: answers.map(|(q, a)| ((*q).into(), (*a).into())).collect(),
        }
    }

    fn deny(message: Option<&str>) -> Answer {
        Answer::Deny {
            message: message.map(Into::into),
        }
    }

    fn reply(settled: &Settled) -> Value {
        assert_eq!(settled.line.matches('\n').count(), 1);
        let line: Value = serde_json::from_str(&settled.line).unwrap();
        assert_eq!(line["type"], "control_response");
        assert_eq!(line["response"]["subtype"], "success");
        line["response"].clone()
    }

    #[test]
    fn what_runs_is_what_was_asked_to_the_letter() {
        let input = r#"{ "z":1.10,"command":"rm -rf b/* \ud83d","a":12345678901234567890123 }"#;
        let mut questions = Questions::default();
        let question = ask(&mut questions, request("r1", "Bash", input));
        let About::Tool {
            name,
            input: shown,
            is_cut: false,
            description,
            reason,
        } = &question.about
        else {
            panic!("{question:?}")
        };
        assert_eq!(name, "Bash");
        assert_eq!(shown["command"], "rm -rf b/* \u{fffd}");
        assert_eq!(description.as_deref(), Some("Tidy up"));
        assert_eq!(reason.as_deref(), Some("Risky"));
        assert_ne!(question.id, "r1");

        // The same request again is no news.
        let again = request("r1", "Bash", input);
        let again = questions.ask(again, Uuid::from_u128(1), "app", None);
        assert_eq!(again, Ok(None));

        let settled = questions.answer(&question.id, allow(&[])).unwrap();
        assert_eq!(settled.outcome, QuestionOutcome::Allowed);
        assert!(
            settled
                .line
                .contains(&format!(r#""behavior":"allow","updatedInput":{input}"#))
        );
    }

    #[test]
    fn only_the_first_answer_counts() {
        let mut questions = Questions::default();
        let [a, b, c] = ["r1", "r2", "r3"]
            .map(|id| ask(&mut questions, request(id, "Bash", r#"{"command":"ls"}"#)).id);
        let settled = questions.answer(&b, deny(Some(" Use mv \n"))).unwrap();
        assert_eq!(settled.outcome, QuestionOutcome::Denied);
        let reply = reply(&settled);
        assert_eq!(reply["request_id"], "r2");
        assert_eq!(reply["response"]["behavior"], "deny");
        let message = reply["response"]["message"].as_str().unwrap();
        assert!(message.ends_with("the user said:\nUse mv"), "{message}");

        let refused = |questions: &mut Questions, id: &str| {
            questions
                .answer(id, allow(&[]))
                .map(|s| s.line)
                .unwrap_err()
        };
        assert!(refused(&mut questions, &b).contains("already been denied"));
        assert!(refused(&mut questions, "r1").contains("no such question"));
        assert_eq!(questions.withdraw("r2"), None);
        assert_eq!(questions.withdraw("r3").as_ref(), Some(&c));
        assert!(refused(&mut questions, &c).contains("waits for this"));
        assert_eq!(questions.withdraw_all(), [a]);
        assert!(questions.is_empty());
    }

    #[test]
    fn choices_need_an_answer_each() {
        let input = r#"{"questions":[
            {"question":"Color?","header":"C","options":[{"label":"Red","description":"r"}],"multiSelect":false},
            {"question":"Size?","header":"S","options":[],"multiSelect":true}]}"#
            .replace('\n', "");
        let mut questions = Questions::default();
        let question = ask(&mut questions, request("r1", "AskUserQuestion", &input));
        let About::Choices { questions: choices } = &question.about else {
            panic!("{question:?}")
        };
        assert!(!choices[0].multi_select && choices[1].multi_select);
        for incomplete in [
            allow(&[]),
            allow(&[("Color?", "Red")]),
            allow(&[("Color?", "Red"), ("Size?", " ")]),
            allow(&[("Color?", "Red"), ("Size?", "S"), ("Else?", "x")]),
        ] {
            questions.answer(&question.id, incomplete).unwrap_err();
        }
        let whole = allow(&[("Color?", "Teal"), ("Size?", "S, M")]);
        let settled = questions.answer(&question.id, whole).unwrap();
        let updated = &reply(&settled)["response"]["updatedInput"];
        assert_eq!(
            updated["answers"],
            json!({"Color?": "Teal", "Size?": "S, M"})
        );
        assert_eq!(updated["questions"][0]["options"][0]["label"], "Red");
    }

    #[test]
    fn plans_and_odd_requests() {
        let mut questions = Questions::default();
        let plan = r##"{"plan":"# Do it","planFilePath":"/p","allowedPrompts":["push"]}"##;
        let question = ask(&mut questions, request("r1", "ExitPlanMode", plan));
        let About::Plan { plan, others } = &question.about else {
            panic!("{question:?}")
        };
        assert_eq!(plan, "# Do it");
        assert_eq!(others.len(), 1);
        assert_eq!(others["allowedPrompts"], r#"["push"]"#);
        assert!(
            questions
                .answer(&question.id, allow(&[("a", "b")]))
                .is_err()
        );
        questions.answer(&question.id, allow(&[])).unwrap();
        // Without readable questions it is a tool like any other.
        let odd = ask(&mut questions, request("r2", "AskUserQuestion", "{}"));
        assert!(matches!(odd.about, About::Tool { .. }));

        for line in [
            r#"{"request_id":"r9","request":{"subtype":"mystery"}}"#,
            r#"{"request_id":"r9","request":{"subtype":"can_use_tool"}}"#,
            r#"{"request_id":"r9"}"#,
        ] {
            let request = transcript::parse(line.as_bytes()).unwrap();
            let line = questions
                .ask(request, Uuid::from_u128(1), "app", None)
                .unwrap_err();
            let line: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(line["response"]["subtype"], "error");
            assert_eq!(line["response"]["request_id"], "r9");
        }
    }

    #[test]
    fn a_large_input_is_shown_in_part_and_says_so() {
        let command = "x".repeat(MAX_SHOWN + 10);
        let mut questions = Questions::default();
        let input = json!({ "command": command, "run_in_background": true }).to_string();
        let question = ask(&mut questions, request("r1", "Bash", &input));
        let About::Tool { input, is_cut, .. } = &question.about else {
            panic!("{question:?}")
        };
        assert!(is_cut);
        assert_eq!(input["run_in_background"], true);
        assert!(summary(&question).len() < 400);
        let settled = questions.answer(&question.id, allow(&[])).unwrap();
        assert!(settled.line.contains(&command));
    }
}
