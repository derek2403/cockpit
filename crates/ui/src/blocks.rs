//! How each kind of tool call looks: commands, scripts, edits, subagents and the rest.

use std::sync::Arc;

use leptos::prelude::*;
use protocol::{TaskInfo, TaskKind, TaskState};
use serde_json::Value;

use crate::chat::Chat;
use crate::copy::CopyButton;
use crate::format::{elapsed, plural, strip_ansi};
use crate::highlight::{file_language, highlight};
use crate::icons::{Glyph, Icon};
use crate::markdown;
use crate::state::use_cockpit;
use crate::tasks::{MessageButton, TaskTime, facts, mark};
use crate::timeline::{Outcome, Step, ToolCall, ToolState, ToolStatus};
use crate::tools::{Detail, Hunk, Mark, detail, language, spelled_out, summarize};

/// How much shows before the rest has to be asked for.
const COMMAND_LINES: usize = 6;
const OUTPUT_LINES: usize = 3;
/// Errors tend to start with a few lines that say little.
const ERROR_LINES: usize = 8;
const SCRIPT_LINES: usize = 6;
const DIFF_LINES: usize = 12;
const LINE_CHARS: usize = 160;
const MAX_DIFF_LINES: usize = 600;
/// Larger texts stay plain, as splitting them up would take noticeable time.
const MAX_HIGHLIGHT: usize = 60_000;
/// Calls faster than this need no time next to them.
const NOTABLE_MS: u64 = 10_000;

#[component]
pub fn ToolView(call: ToolCall) -> impl IntoView {
    match call.name.as_str() {
        "subAgentActivity" => {
            let input = call.input.clone();
            let name = text(&input, "prompt");
            view! {
                <div class="entry is-step">
                    <span>"Subagent · " {name} " "</span>
                    <crate::child::ChildLinks input=input/>
                </div>
            }
            .into_any()
        }
        "collabAgentToolCall" => {
            let input = call.input.clone();
            view! { <LineView call=call /><crate::child::ChildLinks input=input/> }.into_any()
        }
        "Bash" => view! { <CommandView call=call /> }.into_any(),
        "Agent" | "Task" => view! { <AgentView call=call /> }.into_any(),
        "Workflow" => view! { <WorkflowView call=call /> }.into_any(),
        "Edit" | "MultiEdit" | "FileChange" => view! { <EditView call=call /> }.into_any(),
        "Write" => view! { <WriteView call=call /> }.into_any(),
        "TodoWrite" => view! { <TodoView call=call /> }.into_any(),
        "ExitPlanMode" => view! { <PlanView call=call /> }.into_any(),
        _ => view! { <LineView call=call /> }.into_any(),
    }
}

// Shared parts

fn text(input: &Value, key: &str) -> String {
    let value = input.get(key).and_then(Value::as_str);
    value.unwrap_or_default().trim_end().to_owned()
}

pub fn root_path() -> String {
    let cockpit = use_cockpit();
    let folder = cockpit.route.with_untracked(|route| route.folder.clone());
    untrack(|| folder.and_then(|folder| cockpit.folder_path(&folder))).unwrap_or_default()
}

/// The class of the dot, and the state in words. A background task goes on after the
/// call that started it has returned.
fn state_of(call: &ToolCall) -> (&'static str, &'static str) {
    match call.task.with(|task| task.as_ref().map(|task| task.state)) {
        Some(state) if state != TaskState::Unknown && call.state() != ToolState::Error => {
            mark(state)
        }
        _ => match call.state() {
            ToolState::Running => ("is-running", "running"),
            ToolState::Ok => ("is-ok", "done"),
            ToolState::Error => ("is-error", "failed"),
            ToolState::Unknown => ("is-unknown", "no result"),
        },
    }
}

fn step_class(call: &ToolCall, kind: &'static str) -> impl Fn() -> String + Clone + use<> {
    let call = call.clone();
    move || format!("entry is-step tool {kind} {}", state_of(&call).0)
}

fn lines(count: usize) -> String {
    plural(count as u32, "line")
}

/// What stands at the end of a row: the time if it matters, and what came out.
#[component]
fn RowEnd(call: ToolCall, #[prop(optional)] quiet: bool) -> impl IntoView {
    let cockpit = use_cockpit();
    let time = {
        let call = call.clone();
        move || {
            let time = call.elapsed(|| cockpit.now.get())?;
            let notable = time >= NOTABLE_MS || call.state() == ToolState::Running;
            notable.then(|| view! { <span class="time">{elapsed(time)}</span> })
        }
    };
    let result = {
        let call = call.clone();
        move || match call.state() {
            ToolState::Error => Some("Failed".to_owned()),
            ToolState::Unknown => Some("No result".into()),
            ToolState::Ok if quiet => None,
            ToolState::Ok => match call.output_lines()? {
                0 => Some("No output".into()),
                count => Some(lines(count)),
            },
            ToolState::Running => None,
        }
    };
    let state = {
        let call = call.clone();
        move || state_of(&call)
    };
    let running = {
        let state = state.clone();
        move || (state().0 == "is-running").then(|| view! { <span class="pill">"Running"</span> })
    };
    view! {
        <span class="row-end">
            {time}
            {running}
            {move || result().map(|text| view! { <span class="size">{text}</span> })}
            <span class="visually-hidden">{move || state().1}</span>
        </span>
    }
}

/// The dot, name and title that start every call.
#[component]
fn Row(name: String, title: String, children: Children) -> impl IntoView {
    let files = matches!(name.as_str(), "Edit" | "MultiEdit" | "FileChange" | "Write");
    view! {
        <div class="row">
            <i class="dot" aria-hidden="true"></i>
            <span class="tool-name">{name}</span>
            {file_title(title,files)}
            {children()}
        </div>
    }
}

fn file_title(title: String, files: bool) -> AnyView {
    if !files {
        return view! {<span class="tool-title" title=title.clone()>{title.clone()}</span>}
            .into_any();
    }
    let names=title.split(", ").enumerate().map(|(i,path)|{
        let name=path.to_owned();
        if markdown::file_reference(path).is_some() {
            view!{ {(i>0).then_some(", ")} <button type="button" class="chat-file" data-file=name.clone()>{name.clone()}</button> }.into_any()
        }else {name.into_any()}
    }).collect_view();
    view! {<span class="tool-title" title=title.clone()>{names}</span>}.into_any()
}

/// Coloured by kind of token. Longer lines wrap or scroll as the style says.
fn colored(lang: &str, code: &str) -> AnyView {
    if lang.is_empty() || code.len() > MAX_HIGHLIGHT {
        return code.to_owned().into_any();
    }
    let tokens = highlight(lang, code).into_iter();
    let tokens = tokens.map(|(token, text)| match token.class() {
        "" => text.into_any(),
        class => view! { <span class=class>{text}</span> }.into_any(),
    });
    tokens.collect_view().into_any()
}

/// The part of a text that shows at once, if that is not all of it.
fn opening(text: &str, lines: usize) -> Option<&str> {
    let by_line = text.match_indices('\n').nth(lines - 1);
    let by_char = text.char_indices().nth(lines * LINE_CHARS);
    let end = by_line.map_or(text.len(), |(at, _)| at);
    let end = end.min(by_char.map_or(text.len(), |(at, _)| at));
    let rest = &text[end..];
    // Hiding a word or a single line saves nothing.
    let worth_it = rest.len() > 200 || rest.trim_end().matches('\n').count() > 1;
    worth_it.then(|| text[..end].trim_end())
}

/// Text in a surface block: the first lines, and the rest on demand.
#[component]
fn Clip(
    text: String,
    #[prop(optional, into)] lang: String,
    lines: usize,
    /// Scroll long lines instead of wrapping them.
    #[prop(optional)]
    raw: bool,
) -> impl IntoView {
    let chat = expect_context::<Chat>();
    let short = opening(&text, lines).map(str::to_owned);
    let is_long = short.is_some();
    let whole = RwSignal::new(!is_long);
    let body = move || match &short {
        Some(short) if !whole.get() => colored(&lang, short),
        _ => colored(&lang, &text),
    };
    view! {
        <pre class="clip" class:is-raw=raw class:is-whole=move || is_long && whole.get() tabindex=move || (raw || is_long && whole.get()).then_some("0")><code>{body}</code></pre>
        {is_long.then(|| view! {
            <button
                type="button"
                class="more"
                aria-expanded=move || whole.get().to_string()
                on:click=move |_| { chat.release_bottom(); whole.update(|whole| *whole = !*whole) }
            >
                {move || if whole.get() { "Show less" } else { "Show more" }}
                <Icon glyph=Glyph::Chevron />
            </button>
        })}
    }
}

#[component]
fn Part(
    label: &'static str,
    #[prop(optional)] class: &'static str,
    children: Children,
) -> impl IntoView {
    view! {
        <div class=format!("part {class}")>
            <span class="part-label">{label}</span>
            <div class="part-body">{children()}</div>
        </div>
    }
}

/// The result of a call, once there is one.
#[component]
fn Output(
    call: ToolCall,
    lines: usize,
    #[prop(default = "OUT")] label: &'static str,
) -> impl IntoView {
    move || match call.status.get() {
        ToolStatus::Finished(outcome) => output(&outcome, lines, label),
        _ => ().into_any(),
    }
}

fn output(outcome: &Arc<Outcome>, lines: usize, label: &'static str) -> AnyView {
    let content = strip_ansi(&outcome.content);
    let content = content.trim_end().trim_start_matches('\n').to_owned();
    if content.is_empty() && outcome.pictures.is_empty() {
        return ().into_any();
    }
    let pictures = outcome.pictures.clone();
    let class = if outcome.is_error {
        "is-out is-error"
    } else {
        "is-out"
    };
    let label = if outcome.is_error { "ERR" } else { label };
    let lines = if outcome.is_error {
        lines.max(ERROR_LINES)
    } else {
        lines
    };
    let truncated = outcome.truncated;
    let copied = content.clone();
    view! {
        <Part label=label class=class>
            {(!content.is_empty()).then(|| view!{
                <CopyButton text=copied label="Copy output" />
                <Clip text=content lines=lines raw=true />
            })}
            {pictures.into_iter().map(|url| view!{<crate::attachments::ToolPicture url=url />}).collect_view()}
            {truncated.then(|| view! {
                <p class="truncated">{format!("Shortened. The full text is in the transcript on {}.", crate::host::current().name)}</p>
            })}
        </Part>
    }
    .into_any()
}

// Kinds of calls

/// What ran is readable without opening anything, and so is the start of its output.
#[component]
fn CommandView(call: ToolCall) -> impl IntoView {
    let command = text(&call.input, "command").trim_start().to_owned();
    let description = text(&call.input, "description");
    let is_background = call.input.get("run_in_background").and_then(Value::as_bool) == Some(true);
    let name = if is_background {
        "Bash in background"
    } else {
        "Bash"
    };
    let shown = command.clone();
    let class = step_class(&call, "is-command");
    let end = view! { <RowEnd call=call.clone() /> };
    view! {
        <div class=class>
            <Row name=name.to_owned() title=description>
                {end}
            </Row>
            <div class="block">
                <Part label="IN" class="is-in">
                    <Clip text=shown lang="bash" lines=COMMAND_LINES />
                </Part>
                <Output call=call lines=OUTPUT_LINES />
                <CopyButton text=command label="Copy command" />
            </div>
        </div>
    }
}

/// A script that runs several agents.
#[component]
fn WorkflowView(call: ToolCall) -> impl IntoView {
    let title = {
        let line = summarize(&call.name, &call.input, "").detail;
        let known = call.task.get_untracked().map(|task| task.title);
        known.filter(|title| !title.is_empty()).unwrap_or(line)
    };
    let script = text(&call.input, "script");
    let (label, code, lang) = if script.is_empty() {
        let code = serde_json::to_string_pretty(&*call.input).unwrap_or_default();
        ("input", code, "json")
    } else {
        ("script", script, "js")
    };
    // The script itself is no title.
    let title = if title.starts_with("export ") {
        String::new()
    } else {
        title
    };
    let shown = code.clone();
    let class = step_class(&call, "is-workflow");
    let end = view! { <RowEnd call=call.clone() quiet=true /> };
    view! {
        <div class=class>
            <Row name="Workflow".to_owned() title=title>
                {end}
            </Row>
            <div class="block">
                <Part label=label class="is-in">
                    <Clip text=shown lang=lang lines=SCRIPT_LINES raw=true />
                </Part>
                <TaskStatus call=call.clone() />
                <Output call=call lines=OUTPUT_LINES label="result" />
                <CopyButton text=code label="Copy script" />
            </div>
        </div>
    }
}

/// Where a task stands, below what started it.
#[component]
fn TaskStatus(call: ToolCall) -> impl IntoView {
    let task = call.task;
    move || {
        let task = task.get()?;
        let state = mark(task.state).1;
        let known = facts(&task);
        let known = known
            .trim_start_matches("Workflow")
            .trim_start_matches(" \u{b7} ")
            .to_owned();
        let activity = task.activity.clone();
        let activity = activity.filter(|_| task.state == TaskState::Running);
        Some(view! {
            <div class="part is-status">
                <span class="part-label">"status"</span>
                <p class="part-body">
                    <b class="state-word">{state}</b>
                    <TaskTime task=Signal::stored(task) />
                    <span class="muted">{known}</span>
                    {activity.map(|text| view! { <span class="task-now">{text}</span> })}
                </p>
            </div>
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    Prompt,
    Steps,
    Answer,
}

/// A subagent, with its live or final running time.
#[component]
fn AgentView(call: ToolCall) -> impl IntoView {
    let chat = expect_context::<Chat>();
    let field = |key: &str| Some(text(&call.input, key)).filter(|value| !value.is_empty());
    // What the call itself says, until the task has reported.
    let title = summarize(&call.name, &call.input, "").detail;
    let stated = TaskInfo {
        key: String::new(),
        kind: TaskKind::Agent,
        title: if title.is_empty() {
            "Subagent".into()
        } else {
            title
        },
        agent_type: field("subagent_type"),
        model: field("model"),
        state: TaskState::Unknown,
        background: false,
        activity: None,
        tool_count: 0,
        started_at_ms: None,
        ended_at_ms: None,
    };
    let prompt = field("prompt");
    let has_prompt = prompt.is_some();
    let task = {
        let call = call.clone();
        Memo::new(move |_| {
            let mut task = call.task.get().unwrap_or_else(|| stated.clone());
            task.agent_type = task.agent_type.or_else(|| stated.agent_type.clone());
            task.model = task.model.or_else(|| stated.model.clone());
            task.tool_count = task.tool_count.max(call.steps.with(Vec::len) as u32);
            if task.started_at_ms.is_none() {
                let times = call.times.get();
                (task.started_at_ms, task.ended_at_ms) = (times.started_ms, times.ended_ms);
            }
            if task.state == TaskState::Unknown && call.state() == ToolState::Running {
                task.state = TaskState::Running;
            }
            task
        })
    };
    let state = {
        let call = call.clone();
        Memo::new(move |_| state_of(&call))
    };
    let root = StoredValue::new(root_path());
    let steps = call.steps.clone();
    let activity = {
        let steps = steps.clone();
        move || {
            if state.get().0 != "is-running" {
                return None;
            }
            let reported = task.with(|task| task.activity.clone());
            reported.or_else(|| {
                steps.with(|steps| {
                    let step = steps.last()?;
                    let line = root.with_value(|root| summarize(&step.name, &step.input, root));
                    Some(format!("{} {}", line.label, line.detail))
                })
            })
        }
    };
    let status = call.status.clone();
    let answer = Memo::new(move |_| {
        status.with(|status| match status {
            ToolStatus::Finished(outcome) if !outcome.content.trim().is_empty() => {
                Some((outcome.content.clone(), outcome.is_error))
            }
            _ => None,
        })
    });
    let step_count = {
        let steps = steps.clone();
        Memo::new(move |_| steps.with(Vec::len))
    };
    let pane = RwSignal::new(None::<Pane>);
    let tab = move |which: Pane, label: &'static str| {
        view! {
            <button
                type="button"
                class="more"
                aria-expanded=move || (pane.get() == Some(which)).to_string()
                on:click=move |_| {
                    chat.release_bottom();
                    pane.update(|pane| *pane = (*pane != Some(which)).then_some(which));
                }
            >
                {label}
                <Icon glyph=Glyph::Chevron />
            </button>
        }
    };
    let opened = move || {
        match pane.get()? {
        Pane::Prompt => {
            prompt.clone().map(|text| view! { <div class="agent-pane is-prompt" tabindex="0">{text}</div> }.into_any())
        }
        Pane::Steps => {
            Some(view! { <div class="agent-pane" tabindex="0"><StepsView steps=steps.clone() /></div> }.into_any())
        }
        Pane::Answer => answer.get().map(|(text, is_error)| view! {
            <div class="agent-pane markdown" class:is-error=is_error tabindex="0" inner_html=markdown::to_html(&text)></div>
        }.into_any()),
    }
    };
    let class = step_class(&call, "is-agent");
    view! {
        <div class=class>
            <i class="dot" aria-hidden="true"></i>
            <div class="agent">
                <div class="agent-head">
                    <Icon glyph=Glyph::Agent />
                    <span class="agent-title">{move || task.with(|task| task.title.clone())}</span>
                    <span class="row-end">
                        <TaskTime task=task />
                        {move || match state.get() {
                            ("is-running", _) => view! { <span class="pill">"Running"</span> }.into_any(),
                            ("is-ok", _) => view! { <span class="visually-hidden">"done"</span> }.into_any(),
                            (_, word) => view! { <span class="size state-word">{word}</span> }.into_any(),
                        }}
                    </span>
                </div>
                <p class="agent-facts">
                    <span>"Subagent"</span>
                    {move || Some(task.with(facts)).filter(|text| !text.is_empty()).map(|text| view! { <span>" \u{b7} " {text}</span> })}
                </p>
                {move || activity().map(|text| view! { <p class="agent-now" title=text.clone()>{text.clone()}</p> })}
                <div class="agent-tabs">
                    {has_prompt.then(|| tab(Pane::Prompt, "Prompt"))}
                    <Show when=move || step_count.get() != 0>{tab(Pane::Steps, "Steps")}</Show>
                    <Show when=move || answer.with(Option::is_some)>{tab(Pane::Answer, "Answer")}</Show>
                    <crate::child::OpenChild task=Signal::derive(move||task.get()) />
                    <MessageButton task=task />
                </div>
                {opened}
            </div>
        </div>
    }
}

/// The calls of a subagent, as they happen.
#[component]
fn StepsView(steps: ArcRwSignal<Vec<Step>>) -> impl IntoView {
    let root = StoredValue::new(root_path());
    let rows = move || {
        let rows = steps.get().into_iter().map(|step| {
            let line = root.with_value(|root| summarize(&step.name, &step.input, root));
            let class = match step.is_error {
                None => "dot is-running",
                Some(false) => "dot is-ok",
                Some(true) => "dot is-error",
            };
            view! { <li><i class=class aria-hidden="true"></i><b>{line.label}</b> <span>{line.detail}</span></li> }
        });
        rows.collect_view()
    };
    view! { <ul class="steps">{rows}</ul> }
}

/// Without the indentation that all lines share, which would push the code off a phone.
fn dedent(mut hunk: Hunk) -> Hunk {
    let blank = |c: char| c == ' ' || c == '\t';
    let filled = hunk.iter().filter(|(_, line)| !line.trim().is_empty());
    let shared = filled
        .map(|(_, line)| line.len() - line.trim_start_matches(blank).len())
        .min()
        .unwrap_or(0);
    for (_, line) in &mut hunk {
        let indent = line.len() - line.trim_start_matches(blank).len();
        line.drain(..shared.min(indent));
    }
    hunk
}

fn count(hunks: &[Hunk], wanted: Mark) -> usize {
    let lines = hunks.iter().flatten();
    lines.filter(|(mark, _)| *mark == wanted).count()
}

#[component]
fn DiffSize(added: usize, removed: usize) -> impl IntoView {
    view! {
        <span class="diff-size">
            {(added > 0).then(|| view! { <span class="is-plus">"+" {added}</span> })}
            {(removed > 0).then(|| view! { <span class="is-minus">"\u{2212}" {removed}</span> })}
        </span>
    }
}

#[component]
fn EditView(call: ToolCall) -> impl IntoView {
    let summary = summarize(&call.name, &call.input, &root_path());
    let lang = file_language(&text(&call.input, "file_path"));
    let Detail::Diff(hunks) = detail(&call.name, &call.input) else {
        return view! { <LineView call=call /> }.into_any();
    };
    let (added, removed) = (count(&hunks, Mark::Added), count(&hunks, Mark::Removed));
    let class = step_class(&call, "is-edit");
    let end = view! { <RowEnd call=call.clone() quiet=true /> };
    view! {
        <div class=class>
            <Row name=summary.label title=summary.detail>
                <DiffSize added=added removed=removed />
                {end}
            </Row>
            <div class="block is-diff">
                <DiffView hunks=hunks lang=lang />
                <Failure call=call />
            </div>
        </div>
    }
    .into_any()
}

/// "The file has been updated" adds nothing to a diff, but why it was not does.
#[component]
fn Failure(call: ToolCall) -> impl IntoView {
    move || match call.status.get() {
        ToolStatus::Finished(outcome) if outcome.is_error => output(&outcome, OUTPUT_LINES, "OUT"),
        _ => ().into_any(),
    }
}

fn diff_line(lang: &str, mark: Mark, line: &str) -> impl IntoView + use<> {
    let (class, sign) = match mark {
        Mark::Same => ("line", " "),
        Mark::Removed => ("line is-removed", "-"),
        Mark::Added => ("line is-added", "+"),
    };
    view! { <span class=class><i>{sign}</i>{colored(lang, line)}"\n"</span> }
}

/// All that a call would do, without anything folded away: for deciding about it.
pub fn whole(name: &str, input: &Value) -> AnyView {
    let lang = match name {
        "Edit" | "MultiEdit" | "Write" => file_language(&text(input, "file_path")),
        _ => language(name, input).to_owned(),
    };
    match detail(name, input) {
        Detail::Code(code) => colored(&lang, &spelled_out(&code)),
        Detail::Diff(hunks) => {
            let lines = |hunk: &Hunk| {
                let lines = hunk.iter();
                let lines = lines.map(|(mark, line)| diff_line(&lang, *mark, &spelled_out(line)));
                view! { <span class="hunk">{lines.collect_view()}</span> }
            };
            hunks.iter().map(lines).collect_view().into_any()
        }
    }
}

#[component]
fn DiffView(hunks: Vec<Hunk>, lang: String) -> impl IntoView {
    let chat = expect_context::<Chat>();
    let hunks: Vec<Hunk> = hunks.into_iter().map(dedent).collect();
    let total: usize = hunks.iter().map(Vec::len).sum();
    // Hiding a few lines saves nothing.
    let is_long = total > DIFF_LINES + 4;
    let whole = RwSignal::new(!is_long);
    let body = move || {
        let mut room = if whole.get() {
            MAX_DIFF_LINES
        } else {
            DIFF_LINES
        };
        let hunks = hunks.iter().map(|hunk| {
            // Start close to the first change.
            let first = hunk.iter().position(|(mark, _)| *mark != Mark::Same);
            let skip = if whole.get() {
                0
            } else {
                first.unwrap_or(0).saturating_sub(2)
            };
            let shown = hunk.len().saturating_sub(skip).min(room);
            room -= shown;
            let lines = hunk.iter().skip(skip).take(shown);
            let lines = lines.map(|(mark, line)| diff_line(&lang, *mark, line));
            (shown > 0).then(|| view! { <span class="hunk">{lines.collect_view()}</span> })
        });
        hunks.collect_view()
    };
    let label = move || match whole.get() {
        true => "Show less".to_owned(),
        false => format!("Show all {total} lines"),
    };
    view! {
        <pre class="diff" class:is-whole=move || is_long && whole.get() tabindex="0"><code>{body}</code></pre>
        {(total > MAX_DIFF_LINES).then(|| view! {
            <p class="truncated">{format!("Shows the first {MAX_DIFF_LINES} of {total} lines.")}</p>
        })}
        {is_long.then(|| view! {
            <button
                type="button"
                class="more"
                aria-expanded=move || whole.get().to_string()
                on:click=move |_| { chat.release_bottom(); whole.update(|whole| *whole = !*whole) }
            >
                {label}
                <Icon glyph=Glyph::Chevron />
            </button>
        })}
    }
}

/// A new file is all additions, which says less than the code itself.
#[component]
fn WriteView(call: ToolCall) -> impl IntoView {
    let summary = summarize(&call.name, &call.input, &root_path());
    let lang = file_language(&text(&call.input, "file_path"));
    let content = text(&call.input, "content");
    let added = content.lines().count();
    let shown = content.clone();
    let class = step_class(&call, "is-write");
    let end = view! { <RowEnd call=call.clone() quiet=true /> };
    view! {
        <div class=class>
            <Row name=summary.label title=summary.detail>
                <DiffSize added=added removed=0 />
                {end}
            </Row>
            <div class="block">
                <Part label="file" class="is-in">
                    <Clip text=shown lang=lang lines=SCRIPT_LINES raw=true />
                </Part>
                <Failure call=call />
                <CopyButton text=content label="Copy file" />
            </div>
        </div>
    }
}

#[component]
fn TodoView(call: ToolCall) -> impl IntoView {
    let summary = summarize(&call.name, &call.input, "");
    let todos = call.input.get("todos").and_then(Value::as_array);
    let items = todos.into_iter().flatten().map(|todo| {
        let (class, word) = match text(todo, "status").as_str() {
            "completed" => ("is-done", "done"),
            "in_progress" => ("is-now", "in progress"),
            _ => ("", "to do"),
        };
        view! {
            <li class=class>
                <i class="check" aria-hidden="true">{(class == "is-done").then(|| view! { <Icon glyph=Glyph::Check /> })}</i>
                <span>{text(todo, "content")}</span>
                <span class="visually-hidden">{word}</span>
            </li>
        }
    });
    let items = items.collect_view();
    let class = step_class(&call, "is-todo");
    let end = view! { <RowEnd call=call.clone() quiet=true /> };
    view! {
        <div class=class>
            <Row name="To do".to_owned() title=summary.detail>
                {end}
            </Row>
            <ul class="todos">{items}</ul>
        </div>
    }
}

/// The plan Claude proposes at the end of plan mode.
#[component]
fn PlanView(call: ToolCall) -> impl IntoView {
    let plan = text(&call.input, "plan");
    let verdict = move || match call.state() {
        ToolState::Ok => Some("Approved"),
        ToolState::Error => Some("Not approved"),
        _ => None,
    };
    view! {
        <div class="entry is-step tool is-plan is-ok">
            <Row name="Plan".to_owned() title=String::new()>
                <span class="row-end">{move || verdict().map(|word| view! { <span class="size">{word}</span> })}</span>
            </Row>
            <div class="block plan markdown" inner_html=markdown::to_html(&plan)></div>
        </div>
    }
}

/// Any other tool: one line, with the details on demand.
#[component]
fn LineView(call: ToolCall) -> impl IntoView {
    let chat = expect_context::<Chat>();
    let summary = summarize(&call.name, &call.input, &root_path());
    let open = RwSignal::new(false);
    // The row already says all there is to these.
    let lang = language(&call.name, &call.input);
    let says_all = matches!(
        call.name.as_str(),
        "Read" | "Glob" | "WebSearch" | "ToolSearch"
    );
    let body = {
        let call = call.clone();
        move || {
            open.get().then(|| {
                let code = match detail(&call.name, &call.input) {
                    Detail::Code(code) if !says_all => Some(code),
                    _ => None,
                };
                view! {
                    <div class="block">
                        {code.map(|code| view! {
                            <Part label="IN" class="is-in"><Clip text=code lang=lang lines=12 /></Part>
                        })}
                        <Output call=call.clone() lines=16 />
                    </div>
                }
            })
        }
    };
    let class = step_class(&call, "is-line");
    view! {
        <details
            class=class
            on:toggle=move |event| open.set(event_target::<web_sys::HtmlDetailsElement>(&event).open())
        >
            <summary class="row" on:click=move |_| chat.release_bottom()>
                <i class="dot" aria-hidden="true"></i>
                <span class="tool-name">{summary.label}</span>
                {file_title(summary.detail.clone(),matches!(call.name.as_str(),"Read"|"NotebookEdit"|"FileChange"))}
                <span class="row-chevron"><Icon glyph=Glyph::Chevron /></span>
                <RowEnd call=call />
            </summary>
            {body}
        </details>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_texts_start_with_a_few_lines() {
        assert_eq!(opening("cargo test", 4), None);
        assert_eq!(opening("a\nb\nc\nd\ne", 4), None);
        assert_eq!(opening("a\nb\nc\nd\ne\nf", 4), Some("a\nb\nc\nd"));
        let long = "\u{e9}".repeat(4 * LINE_CHARS + 300);
        let shown = opening(&long, 4).map(|s| s.chars().count());
        assert_eq!(shown, Some(4 * LINE_CHARS));
    }

    #[test]
    fn shared_indentation_goes() {
        let line = |s: &str| (Mark::Same, s.to_owned());
        let hunk = vec![line("    a {"), line(""), line("        b"), line("  ")];
        assert_eq!(
            dedent(hunk),
            [line("a {"), line(""), line("    b"), line("")]
        );
        assert_eq!(
            dedent(vec![line("\ta"), line("b")]),
            [line("\ta"), line("b")]
        );
    }
}
