//! MCP elicitation. Only display ordinary form fields. Keep schema validation,
//! original property names and JSON types on the daemon.
use crate::questions::check_length;
use protocol::{About, Answer, Choice, ChoiceOption, QuestionOutcome};
use serde_json::{Value, json};

struct Field {
    key: String,
    schema: Value,
    choice: Choice,
}

pub struct Form(Vec<Field>);

fn options(schema: &Value) -> Option<Vec<ChoiceOption>> {
    let mut values = Vec::new();
    for key in ["enum", "oneOf", "anyOf"] {
        if !schema[key].is_null()
            && schema[key]
                .as_array()
                .is_none_or(|items| items.is_empty() || items.len() > 256)
        {
            return None;
        }
    }
    if schema["type"] == "boolean" {
        values.extend(["true", "false"].map(|s| (s, "")));
    } else if let Some(items) = schema["enum"].as_array() {
        for (i, item) in items.iter().enumerate() {
            values.push((
                item.as_str()?,
                schema["enumNames"][i].as_str().unwrap_or_default(),
            ));
        }
    } else if let Some(items) = schema["oneOf"]
        .as_array()
        .or_else(|| schema["anyOf"].as_array())
    {
        for item in items {
            values.push((
                item["const"].as_str()?,
                item["title"].as_str().unwrap_or_default(),
            ));
        }
    }
    let mut choices: Vec<ChoiceOption> = Vec::new();
    for (label, description) in values {
        if label.trim().is_empty() || choices.iter().any(|item| item.label == label) {
            return None;
        }
        choices.push(ChoiceOption {
            label: label.into(),
            description: description.into(),
            preview: None,
        });
    }
    Some(choices)
}

impl Form {
    pub fn parse(server: &str, message: &str, mode: &str, schema: &Value) -> Option<Self> {
        if !matches!(mode, "form" | "openai/form" | "openaiForm")
            || schema["type"] != "object"
            || schema.to_string().len() > 128 * 1024
            || server.trim().is_empty()
            || message.len() > 32 * 1024
            || (!schema["required"].is_null() && !schema["required"].is_array())
            || ["oneOf", "anyOf", "allOf", "$ref"]
                .iter()
                .any(|key| !schema[key].is_null())
        {
            return None;
        }
        let properties = schema["properties"].as_object()?;
        if properties.is_empty() || properties.len() > 64 {
            return None;
        }
        let required = schema["required"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if required.iter().any(|name| {
            name.as_str()
                .is_none_or(|key| !properties.contains_key(key))
        }) {
            return None;
        }
        let mut fields = Vec::new();
        for (key, spec) in properties {
            let kind = spec["type"].as_str()?;
            let normalized = key.to_ascii_lowercase().replace(['-', '_', ' '], "");
            if normalized.ends_with("password")
                || normalized.ends_with("token")
                || normalized.ends_with("secret")
                || normalized.ends_with("apikey")
                || !matches!(kind, "boolean" | "integer" | "number" | "string" | "array")
                || key.trim().is_empty()
                || spec["format"] == "password"
                || spec["writeOnly"] == true
                || spec["isSecret"] == true
                || !spec["$ref"].is_null()
                || !spec["allOf"].is_null()
                || (kind != "string"
                    && ["enum", "oneOf", "anyOf"]
                        .iter()
                        .any(|k| !spec[k].is_null()))
            {
                return None;
            }
            let multi_select = kind == "array";
            let options = options(if multi_select { &spec["items"] } else { spec })?;
            if multi_select
                && (options.is_empty()
                    || spec["items"]["type"]
                        .as_str()
                        .is_some_and(|v| v != "string"))
            {
                return None;
            }
            let mut question = key.clone();
            if kind == "number" || kind == "integer" {
                question.push_str(&format!(" ({kind})"))
            }
            for extra in ["title", "description", "format"] {
                if let Some(text) = spec[extra].as_str().filter(|s| !s.is_empty() && *s != key) {
                    question.push_str(" · ");
                    question.push_str(text);
                }
            }
            if fields
                .iter()
                .any(|field: &Field| field.choice.question == question)
            {
                return None;
            }
            let header = if fields.is_empty() {
                format!(
                    "MCP · {server}\n{message}\nOnly send information you want to share with this server. Never enter passwords or tokens."
                )
            } else {
                String::new()
            };
            let choice = Choice {
                mcp: true,
                optional: !required.iter().any(|name| name == key),
                fixed: !options.is_empty(),
                question,
                header,
                options,
                multi_select,
            };
            fields.push(Field {
                key: key.clone(),
                schema: spec.clone(),
                choice,
            });
        }
        Some(Self(fields))
    }

    pub fn show(&self) -> About {
        About::Choices {
            questions: self.0.iter().map(|f| f.choice.clone()).collect(),
        }
    }

    pub fn answer(&self, answer: Answer) -> Result<(QuestionOutcome, Value), String> {
        let mut answers = match answer {
            Answer::Deny { .. } => {
                return Ok((QuestionOutcome::Denied, json!({"action":"decline"})));
            }
            Answer::AllowAlways => return Err("MCP forms always require an answer".into()),
            Answer::Allow { answers } => answers,
        };
        check_length(answers.values().map(String::len).sum())?;
        let mut content = json!({});
        for field in &self.0 {
            let choice = &field.choice;
            let Some(value) = answers
                .remove(&choice.question)
                .filter(|s| !s.trim().is_empty())
            else {
                if choice.optional {
                    continue;
                }
                return Err(format!("Answer {}", field.key));
            };
            content[&field.key] = field
                .parse(&value)
                .ok_or_else(|| format!("Check the value for {}", field.key))?;
        }
        if !answers.is_empty() {
            return Err("Unexpected form field".into());
        }
        Ok((
            QuestionOutcome::Allowed,
            json!({"action":"accept","content":content}),
        ))
    }
}

impl Field {
    fn parse(&self, text: &str) -> Option<Value> {
        let spec = &self.schema;
        let offered = |s: &str| self.choice.options.iter().any(|o| o.label == s);
        let size = |n: usize, min: &str, max: &str| {
            spec[min].as_u64().is_none_or(|m| n as u64 >= m)
                && spec[max].as_u64().is_none_or(|m| n as u64 <= m)
        };
        match spec["type"].as_str()? {
            "array" => {
                let items: Vec<String> = serde_json::from_str(text).ok()?;
                (items.len() <= self.choice.options.len()
                    && size(items.len(), "minItems", "maxItems")
                    && items
                        .iter()
                        .enumerate()
                        .all(|(i, s)| offered(s) && !items[..i].contains(s)))
                .then(|| json!(items))
            }
            "string" => (size(text.chars().count(), "minLength", "maxLength")
                && (!self.choice.fixed || offered(text)))
            .then(|| json!(text)),
            "boolean" => text.parse::<bool>().ok().map(Value::Bool),
            "integer" | "number" => {
                let v: Value = serde_json::from_str(text).ok()?;
                let n = v.as_f64()?;
                if (spec["type"] == "integer" && !v.is_i64() && !v.is_u64())
                    || spec["minimum"].as_f64().is_some_and(|m| n < m)
                    || spec["maximum"].as_f64().is_some_and(|m| n > m)
                {
                    return None;
                }
                Some(v)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_forms_never_become_plain_questions() {
        for property in [
            json!({"type":"object"}),
            json!({"type":"string","format":"password"}),
            json!({"type":"string","writeOnly":true}),
            json!({"type":"array","items":{"type":"string"}}),
            json!({"type":"string","enum":[]}),
            json!({"type":"string","oneOf":[{"type":"object"}]}),
        ] {
            let schema = json!({"type":"object","properties":{"item":property}});
            assert!(Form::parse("notes", "Question", "form", &schema).is_none());
        }
        let schema = json!({"type":"object","properties":{"apiKey":{"type":"string"}}});
        assert!(Form::parse("notes", "Question", "form", &schema).is_none());
        let schema = json!({"type":"object","properties":{"item":{"type":"string"}}});
        assert!(Form::parse("notes", "Question", "url", &schema).is_none());
    }

    #[test]
    fn form_answers_are_typed_and_checked_before_sending() {
        let schema = json!({"type":"object","properties":{"n":{"type":"integer","minimum":2},"notes":{"type":"string"},
            "tags":{"type":"array","items":{"anyOf":[{"const":"A, B","title":"Pair"},{"const":"C","title":"Single"}]}}},
            "required":["n","tags"]});
        let form = Form::parse("notes", "Question", "form", &schema).unwrap();
        let answer = |n: &str, tags: &str| Answer::Allow {
            answers: [
                ("n (integer)".into(), n.into()),
                ("tags".into(), tags.into()),
            ]
            .into(),
        };
        assert!(form.answer(answer("1", r#"["C"]"#)).is_err());
        assert!(form.answer(answer("2.3", r#"["C"]"#)).is_err());
        assert!(form.answer(answer("2", r#"["D"]"#)).is_err());
        assert!(form.answer(answer("2", r#"["C","C"]"#)).is_err());
        let (_, result) = form.answer(answer("2", r#"["A, B","C"]"#)).unwrap();
        assert_eq!(
            result,
            json!({"action":"accept","content":{"n":2,"tags":["A, B","C"]}})
        );
        assert_eq!(
            form.answer(Answer::Deny { message: None }).unwrap().1,
            json!({"action":"decline"})
        );
    }
}
