//! What Claude may only do once the user has said so: the requests of the CLI, which waits
//! for each of them, and the answers to them.
//!
//! Nothing here allows anything by itself. The only line that does is made by
//! [`Questions::answer`], from an answer that a client has sent.

use std::collections::{BTreeMap, HashMap};

use protocol::{About, Answer, Asker, Choice, MAX_PROMPT_BYTES, Question, QuestionOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use uuid::Uuid;

use crate::{
    state::now_ms,
    transcript::{self, short, trim_input_to},
};

/// Larger inputs are shown in part, which the question then says.
const MAX_SHOWN: usize = 1 << 20;

/// A `control_request` line. The CLI does nothing else in that place until it is answered.
#[derive(Debug, Deserialize)]
pub struct Request {
    pub request_id: String,
    #[serde(default)]
    request: Option<Body>,
}

#[derive(Debug, Deserialize)]
struct Body {
    subtype: String,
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

struct Open {
    request_id: String,
    input: Box<RawValue>,
    question: Question,
}

/// What an answer comes down to: the line for the CLI, and what to tell the clients.
#[derive(Debug)]
pub struct Settled {
    pub line: String,
    pub outcome: QuestionOutcome,
}

/// The questions of one run.
#[derive(Default)]
pub struct Questions {
    open: Vec<Open>,
    closed: HashMap<String, QuestionOutcome>,
}

impl Questions {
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
        let Some(body) = request.filter(|body| body.subtype == "can_use_tool") else {
            return refuse("cockpit does not support this request");
        };
        let (Some(name), Some(input)) = (body.tool_name, body.input) else {
            return refuse("cockpit could not read this request");
        };
        let Ok(shown) = transcript::parse::<Value>(input.get().as_bytes()) else {
            return refuse("cockpit could not read this request");
        };
        let said = |text: Option<Value>| {
            let text = text?.as_str()?.trim().to_owned();
            (!text.is_empty()).then_some(text)
        };
        let question = Question {
            id: Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            folder: folder.to_owned(),
            asked_at_ms: now_ms(),
            tool_use_id: body.tool_use_id,
            agent,
            about: about(
                name,
                shown,
                said(body.description),
                said(body.decision_reason),
            ),
        };
        self.open.push(Open {
            request_id,
            input,
            question: question.clone(),
        });
        Ok(Some(question))
    }

    /// Closes the question if the answer fits it, so that there is never a second line.
    pub fn answer(&mut self, id: &str, answer: Answer) -> Result<Settled, String> {
        let Some(at) = self.open.iter().position(|open| open.question.id == id) else {
            return Err(match self.closed.get(id) {
                Some(QuestionOutcome::Allowed) => "This has already been allowed".into(),
                Some(QuestionOutcome::Denied) => "This has already been denied".into(),
                Some(QuestionOutcome::Withdrawn) => {
                    "Claude does not wait for this answer any more".into()
                }
                None => NOT_OPEN.into(),
            });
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
        let id = self.open.remove(at).question.id;
        self.closed.insert(id.clone(), QuestionOutcome::Withdrawn);
        id
    }
}

/// For a question of a run that is over, or of none at all.
pub const NOT_OPEN: &str = "There is no such question, or its run is over";

fn about(name: String, input: Value, description: Option<String>, reason: Option<String>) -> About {
    if name == "AskUserQuestion"
        && let Some(questions) = choices(&input)
    {
        return About::Choices { questions };
    }
    if name == "ExitPlanMode"
        && let Some(plan) = input.get("plan").and_then(Value::as_str)
    {
        let plan = plan.to_owned();
        return About::Plan { plan };
    }
    let (input, is_cut) = trim_input_to(input, MAX_SHOWN);
    About::Tool {
        name,
        input,
        is_cut,
        description,
        reason,
    }
}

fn choices(input: &Value) -> Option<Vec<Choice>> {
    let questions = Vec::<Choice>::deserialize(input.get("questions")?).ok()?;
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
    let (reply, outcome) = match answer {
        Answer::Allow { answers } => {
            let input = match &open.question.about {
                About::Choices { questions } => with_answers(&open.input, questions, answers)?,
                _ if answers.is_empty() => open.input.clone(),
                _ => return Err("This question can only be allowed or denied".into()),
            };
            let updated_input = input;
            (Reply::Allow { updated_input }, QuestionOutcome::Allowed)
        }
        Answer::Deny { message } => {
            let message = message.as_deref().map(str::trim).unwrap_or_default();
            check_length(message.len())?;
            let message = denial(&open.question.about, message);
            (Reply::Deny { message }, QuestionOutcome::Denied)
        }
    };
    let response = Response {
        kind: "control_response",
        response: Success {
            subtype: "success",
            request_id: &open.request_id,
            response: reply,
        },
    };
    let line = serde_json::to_string(&response).map_err(|e| e.to_string())?;
    Ok(Settled {
        line: line + "\n",
        outcome,
    })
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

fn check_length(bytes: usize) -> Result<(), String> {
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
struct Response<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    response: Success<'a>,
}

#[derive(Serialize)]
struct Success<'a> {
    subtype: &'static str,
    request_id: &'a str,
    response: Reply,
}

#[derive(Serialize)]
#[serde(tag = "behavior", rename_all = "snake_case")]
enum Reply {
    Allow {
        #[serde(rename = "updatedInput")]
        updated_input: Box<RawValue>,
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
        assert!(refused(&mut questions, &c).contains("not wait"));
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
        let plan = request("r1", "ExitPlanMode", r##"{"plan":"# Do it"}"##);
        let question = ask(&mut questions, plan);
        assert!(matches!(&question.about, About::Plan { plan } if plan == "# Do it"));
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
        let input = json!({ "command": command }).to_string();
        let question = ask(&mut questions, request("r1", "Bash", &input));
        assert!(matches!(question.about, About::Tool { is_cut: true, .. }));
        assert!(summary(&question).len() < 400);
        let settled = questions.answer(&question.id, allow(&[])).unwrap();
        assert!(settled.line.contains(&command));
    }
}
