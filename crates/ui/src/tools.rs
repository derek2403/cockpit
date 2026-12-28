//! One-line summaries and detail views of tool calls.

use serde_json::Value;

const MAX_DIFF_CELLS: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub label: String,
    pub detail: String,
}

fn text<'a>(input: &'a Value, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or("")
}

fn first_line(s: &str) -> String {
    let mut lines = s.lines().map(str::trim).filter(|l| !l.is_empty());
    let first: String = lines.next().unwrap_or("").chars().take(300).collect();
    if lines.next().is_some() {
        first + " \u{2026}"
    } else {
        first
    }
}

/// Shows paths inside the project relative to it.
pub fn short_path(path: &str, root: &str) -> String {
    let root = root.trim_end_matches('/');
    match path.strip_prefix(root) {
        Some(rest) if !root.is_empty() && rest.starts_with('/') => rest[1..].to_owned(),
        _ => path.to_owned(),
    }
}

pub fn summarize(name: &str, input: &Value, root: &str) -> Summary {
    let path = |key| short_path(text(input, key), root);
    let detail = match name {
        "Bash" => match first_line(text(input, "description")) {
            said if said.is_empty() => first_line(text(input, "command")),
            said => said,
        },
        "Workflow" => workflow_title(input),
        "Read" => match (
            input.get("offset").and_then(Value::as_u64),
            input.get("limit").and_then(Value::as_u64),
        ) {
            (Some(from), Some(n)) => format!(
                "{}:{from}-{}",
                path("file_path"),
                from + n.saturating_sub(1)
            ),
            (Some(from), None) => format!("{}:{from}", path("file_path")),
            _ => path("file_path"),
        },
        "Write" | "Edit" | "MultiEdit" => path("file_path"),
        "FileChange" => input["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| short_path(text(c, "path"), root))
            .collect::<Vec<_>>()
            .join(", "),
        "NotebookEdit" => path("notebook_path"),
        "Grep" | "Glob" => match path("path") {
            p if p.is_empty() => text(input, "pattern").to_owned(),
            p => format!("{} in {p}", text(input, "pattern")),
        },
        "WebFetch" => text(input, "url").to_owned(),
        "WebSearch" | "ToolSearch" => text(input, "query").to_owned(),
        "Task" | "Agent" => first_line(text(input, "description")),
        "Skill" => text(input, "skill").to_owned(),
        "TodoWrite" => match input.get("todos").and_then(Value::as_array) {
            Some(todos) => {
                let done = todos
                    .iter()
                    .filter(|t| text(t, "status") == "completed")
                    .count();
                format!("{done} of {} done", todos.len())
            }
            None => String::new(),
        },
        _ => fallback(input),
    };
    let label = match name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
    {
        Some((server, tool)) => format!("{server}: {tool}"),
        None => name.to_owned(),
    };
    Summary { label, detail }
}

/// A workflow is described in the script itself: `meta = { description: '...' }`.
fn workflow_title(input: &Value) -> String {
    let in_script = |key: &str| {
        let head: String = text(input, "script").chars().take(4_000).collect();
        let rest = head.split_once(&format!("{key}:"))?.1.trim_start();
        let quote = rest.chars().next().filter(|c| "'\"`".contains(*c))?;
        let (value, _) = rest[1..].split_once(quote)?;
        Some(first_line(value))
    };
    ["description", "name"]
        .iter()
        .map(|key| first_line(text(input, key)))
        .find(|said| !said.is_empty())
        .or_else(|| in_script("description"))
        .or_else(|| in_script("name"))
        .unwrap_or_else(|| text(input, "scriptPath").to_owned())
}

fn fallback(input: &Value) -> String {
    const PREFERRED: [&str; 8] = [
        "description",
        "command",
        "file_path",
        "path",
        "query",
        "pattern",
        "url",
        "prompt",
    ];
    let preferred = PREFERRED
        .iter()
        .map(|key| text(input, key))
        .find(|s| !s.is_empty());
    let any = || {
        input
            .as_object()?
            .values()
            .filter_map(Value::as_str)
            .find(|s| !s.is_empty())
    };
    first_line(preferred.or_else(any).unwrap_or(""))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detail {
    /// See [`language`].
    Code(String),
    Diff(Vec<Hunk>),
}

pub type Hunk = Vec<(Mark, String)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Same,
    Removed,
    Added,
}

/// What [`Detail::Code`] of a call is written in, for `highlight`.
/// By which an agent sends another one of its task to work.
pub const ASK_AGENT: &str = "mcp__cockpit_brain__ask_agent";

pub fn language(name: &str, input: &Value) -> &'static str {
    match name {
        "Bash" => "bash",
        "Workflow" if !text(input, "script").is_empty() => "js",
        "Task" | "Agent" if !text(input, "prompt").is_empty() => "",
        ASK_AGENT if !text(input, "message").is_empty() => "",
        _ => "json",
    }
}

pub fn detail(name: &str, input: &Value) -> Detail {
    let hunk = |edit: &Value| diff(text(edit, "old_string"), text(edit, "new_string"));
    match name {
        "Bash" => Detail::Code(text(input, "command").to_owned()),
        "Workflow" if !text(input, "script").is_empty() => {
            Detail::Code(text(input, "script").to_owned())
        }
        "Task" | "Agent" if !text(input, "prompt").is_empty() => {
            Detail::Code(text(input, "prompt").to_owned())
        }
        ASK_AGENT if !text(input, "message").is_empty() => {
            Detail::Code(text(input, "message").to_owned())
        }
        "FileChange" => Detail::Diff(
            input["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|change| {
                    let mut lines = vec![(Mark::Same, text(change, "path").to_owned())];
                    let kind = text(&change["kind"], "type");
                    lines.extend(text(change, "diff").lines().map(|line| match kind {
                        "add" => (Mark::Added, line.into()),
                        "delete" => (Mark::Removed, line.into()),
                        _ if line.starts_with('+') => (Mark::Added, line[1..].into()),
                        _ if line.starts_with('-') => (Mark::Removed, line[1..].into()),
                        _ => (Mark::Same, line.into()),
                    }));
                    lines
                })
                .collect(),
        ),
        "Edit" => Detail::Diff(vec![hunk(input)]),
        "MultiEdit" => match input.get("edits").and_then(Value::as_array) {
            Some(edits) => Detail::Diff(edits.iter().map(hunk).collect()),
            None => pretty(input),
        },
        "Write" => Detail::Diff(vec![diff("", text(input, "content"))]),
        _ => pretty(input),
    }
}

/// What [`detail`] leaves out, such as `run_in_background`. Whoever is to allow a call has
/// to see all of it. The description is not part of what runs.
pub fn extras(name: &str, input: &Value) -> Vec<(String, String)> {
    if name == "FileChange" {
        return fields_besides(input, &[])
            .filter(|(key, _)| key != "changes")
            .collect();
    }
    if name == "MultiEdit"
        && let Some(edits) = input.get("edits").and_then(Value::as_array)
    {
        let of_edits = edits.iter().enumerate().flat_map(|(at, edit)| {
            let fields = fields_besides(edit, &["old_string", "new_string"]);
            fields.map(move |(key, value)| (format!("{key} in change {}", at + 1), value))
        });
        let others = fields_besides(input, &["file_path"]).filter(|(key, _)| key != "edits");
        return others.chain(of_edits).collect();
    }
    let shown: &[&str] = match name {
        "Bash" => &["command", "description"],
        "Workflow" if !text(input, "script").is_empty() => &["script"],
        "Task" | "Agent" if !text(input, "prompt").is_empty() => &["prompt", "description"],
        ASK_AGENT if !text(input, "message").is_empty() => &["message"],
        "Edit" => &["file_path", "old_string", "new_string"],
        "Write" => &["file_path", "content"],
        _ => return Vec::new(),
    };
    fields_besides(input, shown).collect()
}

/// What is not text cannot have been shown either.
fn fields_besides<'a>(
    input: &'a Value,
    shown: &'a [&str],
) -> impl Iterator<Item = (String, String)> + use<'a> {
    let fields = input.as_object().into_iter().flatten();
    fields
        .filter(|(key, value)| !(shown.contains(&key.as_str()) && value.is_string()))
        .map(|(key, value)| {
            let text = value.as_str().map(str::to_owned);
            (key.clone(), text.unwrap_or_else(|| value.to_string()))
        })
}

/// Spells out characters that do not show or that change the order of others, so that a
/// text cannot look like something else.
pub fn spelled_out(text: &str) -> String {
    let is_hidden = |c: char| {
        (c.is_control() && c != '\n' && c != '\t')
            // Spaces that are no spaces to a shell, and letters without a shape.
            || matches!(c, '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}'
                | '\u{34f}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{2800}'
                | '\u{3164}' | '\u{ffa0}')
            || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}' | '\u{fff0}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
    };
    if !text.contains(is_hidden) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut before = None;
    for c in text.chars() {
        // These two only shape the symbol before them.
        let in_symbol = matches!(c, '\u{fe0f}' | '\u{200d}')
            && before.is_some_and(|b: char| {
                b == '\u{fe0f}' || matches!(b, '\u{2100}'..='\u{27bf}' | '\u{1f000}'..='\u{1faff}')
            });
        if is_hidden(c) && !in_symbol {
            out += &format!("[U+{:04X}]", c as u32);
            before = None;
        } else {
            out.push(c);
            before = Some(c);
        }
    }
    out
}

fn pretty(input: &Value) -> Detail {
    Detail::Code(serde_json::to_string_pretty(input).unwrap_or_default())
}

/// Line diff by longest common subsequence. Very large inputs fall back to
/// "all removed, all added" rather than blocking the page.
pub fn diff(old: &str, new: &str) -> Hunk {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let (old_rest, new_rest) = (&old[head..], &new[head..]);
    let tail = old_rest
        .iter()
        .rev()
        .zip(new_rest.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let a = &old_rest[..old_rest.len() - tail];
    let b = &new_rest[..new_rest.len() - tail];

    let line = |mark, s: &&str| (mark, (*s).to_owned());
    let mut out: Hunk = old[..head].iter().map(|s| line(Mark::Same, s)).collect();
    if a.len().saturating_mul(b.len()) > MAX_DIFF_CELLS {
        out.extend(a.iter().map(|s| line(Mark::Removed, s)));
        out.extend(b.iter().map(|s| line(Mark::Added, s)));
    } else {
        let width = b.len() + 1;
        let mut common = vec![0u32; (a.len() + 1) * width];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                common[i * width + j] = if a[i] == b[j] {
                    common[(i + 1) * width + j + 1] + 1
                } else {
                    common[(i + 1) * width + j].max(common[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < a.len() || j < b.len() {
            if i < a.len() && j < b.len() && a[i] == b[j] {
                out.push(line(Mark::Same, &a[i]));
                (i, j) = (i + 1, j + 1);
            } else if i < a.len()
                && (j == b.len() || common[(i + 1) * width + j] >= common[i * width + j + 1])
            {
                out.push(line(Mark::Removed, &a[i]));
                i += 1;
            } else {
                out.push(line(Mark::Added, &b[j]));
                j += 1;
            }
        }
    }
    out.extend(
        old_rest[old_rest.len() - tail..]
            .iter()
            .map(|s| line(Mark::Same, s)),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn detail_of(name: &str, input: Value) -> String {
        summarize(name, &input, "/u/dev/agave").detail
    }

    #[test]
    fn summaries() {
        assert_eq!(
            detail_of("Bash", json!({"command": "\n  cargo test\n"})),
            "cargo test"
        );
        assert_eq!(
            detail_of("Bash", json!({"command": "cd x\nmake"})),
            "cd x \u{2026}"
        );
        assert_eq!(
            detail_of(
                "Bash",
                json!({"command": "ls", "description": "List files"})
            ),
            "List files"
        );
        for (input, title) in [
            (
                json!({"script": "export const meta = {\n name: 'x',\n description: 'Do it',\n}"}),
                "Do it",
            ),
            (json!({"script": "meta = { name: \"x\" }"}), "x"),
            (json!({"script": "description: \u{e9}"}), ""),
            (json!({"scriptPath": "/a/b.js"}), "/a/b.js"),
        ] {
            assert_eq!(detail_of("Workflow", input), title);
        }
        assert_eq!(
            detail_of("Read", json!({"file_path": "/u/dev/agave/src/a.rs"})),
            "src/a.rs"
        );
        assert_eq!(
            detail_of(
                "Read",
                json!({"file_path": "/u/dev/agave/a.rs", "offset": 10, "limit": 5})
            ),
            "a.rs:10-14"
        );
        assert_eq!(
            detail_of("Edit", json!({"file_path": "/etc/hosts"})),
            "/etc/hosts"
        );
        assert_eq!(
            detail_of("Grep", json!({"pattern": "fn", "path": "/u/dev/agave/src"})),
            "fn in src"
        );
        assert_eq!(detail_of("Glob", json!({"pattern": "**/*.rs"})), "**/*.rs");
        assert_eq!(
            detail_of(
                "TodoWrite",
                json!({"todos": [{"status": "completed"}, {"status": "pending"}]})
            ),
            "1 of 2 done"
        );
        let mcp = summarize("mcp__github__get_pr", &json!({"n": 1, "repo": "x"}), "");
        assert_eq!(
            (mcp.label.as_str(), mcp.detail.as_str()),
            ("github: get_pr", "x")
        );
        assert_eq!(detail_of("Odd", Value::Null), "");
        let ask = json!({"agent": "Check", "message": "one\ntwo"});
        assert!(matches!(detail(ASK_AGENT, &ask), Detail::Code(text) if text == "one\ntwo"));
        assert_eq!(
            extras(ASK_AGENT, &ask),
            [("agent".to_owned(), "Check".to_owned())]
        );
    }

    #[test]
    fn paths_only_shorten_inside_the_root() {
        assert_eq!(
            short_path("/u/dev/agave-2/x", "/u/dev/agave"),
            "/u/dev/agave-2/x"
        );
        assert_eq!(short_path("/x", ""), "/x");
        assert_eq!(short_path("/u/dev/agave/x", "/u/dev/agave/"), "x");
    }

    fn marks(old: &str, new: &str) -> String {
        diff(old, new)
            .iter()
            .map(|(m, l)| {
                let sign = match m {
                    Mark::Same => ' ',
                    Mark::Removed => '-',
                    Mark::Added => '+',
                };
                format!("{sign}{l};")
            })
            .collect()
    }

    #[test]
    fn codex_diff_keeps_the_kind_of_each_change() {
        let input = json!({"changes":[
           {"path":"a","kind":{"type":"add"},"diff":"+value"},
           {"path":"b","kind":{"type":"update"},"diff":"@@\n-old\n+new"},
           {"path":"c","kind":{"type":"delete"},"diff":"gone"}
        ]});
        let Detail::Diff(hunks) = detail("FileChange", &input) else {
            panic!()
        };
        assert_eq!(hunks[0][1], (Mark::Added, "+value".into()));
        assert_eq!(hunks[1][2], (Mark::Removed, "old".into()));
        assert_eq!(hunks[1][3], (Mark::Added, "new".into()));
        assert_eq!(hunks[2][1], (Mark::Removed, "gone".into()));
    }

    #[test]
    fn diffs() {
        assert_eq!(marks("a\nb\nc", "a\nx\nc"), " a;-b;+x; c;");
        assert_eq!(marks("a\nb\nc\nd", "a\nc\ne\nd"), " a;-b; c;+e; d;");
        assert_eq!(marks("", "a\nb"), "+a;+b;");
        assert_eq!(marks("a", ""), "-a;");
        assert_eq!(marks("a\na", "a"), " a;-a;");
    }

    #[test]
    fn huge_diffs_stay_linear() {
        let old: String = (0..3000).map(|i| format!("o{i}\n")).collect();
        let new: String = (0..3000).map(|i| format!("n{i}\n")).collect();
        assert_eq!(diff(&old, &new).len(), 6000);
    }

    #[test]
    fn nothing_about_a_call_stays_hidden() {
        let input = json!({"command": "ls", "description": "x", "run_in_background": true,
            "timeout": 5, "note": "a"});
        let field = |key: &str, value: &str| (key.to_owned(), value.to_owned());
        assert_eq!(
            extras("Bash", &input),
            [
                field("note", "a"),
                field("run_in_background", "true"),
                field("timeout", "5")
            ]
        );
        let edit =
            json!({"file_path": "a", "old_string": "", "new_string": "b", "replace_all": true});
        assert_eq!(extras("Edit", &edit), [field("replace_all", "true")]);
        let edits = json!({"file_path": "a", "edits": [{"old_string": "a", "new_string": "b"},
            {"old_string": "", "new_string": "b", "replace_all": true}]});
        assert_eq!(
            extras("MultiEdit", &edits),
            [field("replace_all in change 2", "true")]
        );
        // Nothing to show under its own heading, so it is listed.
        let odd = json!({"command": ["rm", "x"]});
        assert_eq!(extras("Bash", &odd), [field("command", "[\"rm\",\"x\"]")]);
        // Shown as a whole.
        assert!(extras("WebFetch", &json!({"url": "x"})).is_empty());
        assert!(extras("Bash", &Value::Null).is_empty());

        assert_eq!(
            spelled_out("ls\t\u{e9}\n\u{1f600}"),
            "ls\t\u{e9}\n\u{1f600}"
        );
        assert_eq!(
            spelled_out("a\r\u{202e}b\u{200b}\u{1b}[1m"),
            "a[U+000D][U+202E]b[U+200B][U+001B][1m"
        );
        assert_eq!(
            spelled_out("rm\u{a0}\u{3164}x\u{fe0f}\u{e0101}"),
            "rm[U+00A0][U+3164]x[U+FE0F][U+E0101]"
        );
        // Symbols of several characters stay whole.
        let symbols = "\u{26a0}\u{fe0f} \u{1f469}\u{200d}\u{1f4bb}";
        assert_eq!(spelled_out(symbols), symbols);
        assert_eq!(
            spelled_out("\u{26a0}\u{fe0f}\u{200b}"),
            "\u{26a0}\u{fe0f}[U+200B]"
        );
    }

    #[test]
    fn details() {
        let input =
            json!({"file_path": "a", "edits": [{"old_string": "a", "new_string": "b"}, {}]});
        assert!(
            matches!(detail("MultiEdit", &input), Detail::Diff(h) if h.len() == 2 && h[0].len() == 2)
        );
        assert_eq!(
            detail("Bash", &json!({"command": "ls"})),
            Detail::Code("ls".into())
        );
        let script = json!({"script": "let a"});
        assert_eq!(detail("Workflow", &script), Detail::Code("let a".into()));
        assert_eq!(language("Workflow", &script), "js");
        assert_eq!(language("Workflow", &json!({"scriptPath": "a"})), "json");
        assert_eq!(
            detail("Agent", &json!({"prompt": "Look"})),
            Detail::Code("Look".into())
        );
        assert!(matches!(detail("X", &json!({"a": 1})), Detail::Code(s) if s.contains("\"a\": 1")));
    }
}
