//! The saved commands, and those that the project's files suggest.

use leptos::prelude::*;
use protocol::{FixRequest, RunCommand, RunResult, SavedCommand, Suggestion};

use super::Runs;
use crate::format::{age_words, duration, elapsed};
use crate::icons::{Glyph, Icon};
use crate::previews::Previews;
use crate::state::use_cockpit;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    New,
    Running,
    Passed,
    Failed,
    Stopped,
}

impl Mark {
    fn of(last: Option<&RunResult>) -> Self {
        match last {
            None => Self::New,
            Some(last) if last.ended_ms.is_none() => Self::Running,
            Some(last) if last.stopped => Self::Stopped,
            Some(last) if last.exit == Some(0) => Self::Passed,
            Some(_) => Self::Failed,
        }
    }

    fn class(self) -> &'static str {
        match self {
            Self::New | Self::Stopped => "run-state",
            Self::Running => "run-state is-running",
            Self::Passed => "run-state is-passed",
            Self::Failed => "run-state is-failed",
        }
    }
}

/// How the last run went, in words.
fn describe(last: Option<&RunResult>, now_ms: u64) -> String {
    let Some(last) = last else {
        return "Not run yet".into();
    };
    let Some(ended) = last.ended_ms else {
        let time = elapsed(now_ms.saturating_sub(last.started_ms));
        return format!("Running, {time}");
    };
    let ago = age_words(now_ms, ended);
    let took = duration(ended.saturating_sub(last.started_ms));
    match (Mark::of(Some(last)), last.exit) {
        (Mark::Stopped, _) => format!("Stopped {ago}"),
        (Mark::Passed, _) => format!("Passed in {took}, {ago}"),
        (_, Some(code)) => format!("Failed with exit code {code}, {ago}"),
        (_, None) => format!("Ended by a signal, {ago}"),
    }
}

fn place(command: &str, folder: &str) -> String {
    match folder {
        "" => command.to_owned(),
        folder => format!("{command}  (in {folder})"),
    }
}

/// Whose actions are out after a tap on those of `id`.
fn toggled(chosen: Option<u64>, id: u64) -> Option<u64> {
    (chosen != Some(id)).then_some(id)
}

#[component]
pub fn Commands() -> impl IntoView {
    let runs = use_cockpit().runs;
    // The one whose actions are out.
    let chosen = RwSignal::new(None::<u64>);
    view! {
        <ul class="run-list">
            <For
                each=move || runs.read(|page| page.commands.iter().map(|c| c.command.id).collect::<Vec<_>>())
                key=|id| *id
                children=move |id| view! { <Row runs=runs id=id chosen=chosen /> }
            />
        </ul>
    }
}

#[component]
fn Row(runs: Runs, id: u64, chosen: RwSignal<Option<u64>>) -> impl IntoView {
    let cockpit = use_cockpit();
    let previews: Previews = expect_context();
    let saved = Memo::new(move |before: Option<&SavedCommand>| {
        let found = runs.read(|page| page.commands.iter().find(|c| c.command.id == id).cloned());
        found.or_else(|| before.cloned()).unwrap_or_default()
    });
    let mark = Memo::new(move |_| saved.with(|saved| Mark::of(saved.last.as_ref())));
    let name = move || saved.with(|saved| saved.command.name.clone());
    let command = move || saved.with(|saved| place(&saved.command.command, &saved.command.folder));
    let state = move || {
        let last = saved.with(|saved| saved.last.clone());
        describe(last.as_ref(), cockpit.now.get())
    };
    let has_output = Memo::new(move |_| {
        saved.with(|saved| {
            saved
                .last
                .as_ref()
                .is_some_and(|last| last.terminal.is_some())
        })
    });
    let port = Memo::new(move |_| saved.with(|saved| saved.last.as_ref()?.port));
    let is_out = Memo::new(move |_| chosen.get() == Some(id));
    let toggle = move || chosen.update(|chosen| *chosen = toggled(*chosen, id));
    let open = move |_| {
        let saved = saved.get_untracked();
        match saved.last.filter(|last| last.terminal.is_some()) {
            Some(last) => runs.show_output(cockpit, &saved.command.name, &last),
            None => toggle(),
        }
    };
    let is_running = move || mark.get() == Mark::Running;
    let run_label = move || format!("{} {}", if is_running() { "Stop" } else { "Run" }, name());
    let act = move |_| {
        if untrack(is_running) {
            runs.stop(cockpit, id);
        } else {
            runs.start(cockpit, id);
        }
    };
    let at = move || runs.read(|page| page.commands.iter().position(|c| c.command.id == id));
    let is_last = move || runs.read(|page| page.commands.len()) == at().unwrap_or_default() + 1;
    let edit = move |_| {
        chosen.set(None);
        runs.form.set(Some(saved.get_untracked().command));
    };
    view! {
        <li class="run-item" class:is-new=move || mark.get() == Mark::New>
            <div class="run-row">
                <button type="button" class="run-open" on:click=open
                    title=move || if has_output.get() { "Show the output" } else { "Actions" }
                >
                    <strong>{name}</strong>
                    <code>{command}</code>
                    <span class=move || mark.get().class()>{state}</span>
                </button>
                <button type="button" class="icon-button run-go" class:is-running=is_running
                    aria-label=run_label title=run_label disabled=runs.busy on:click=act
                >
                    {move || view! { <Icon glyph=if is_running() { Glyph::Stop } else { Glyph::Play } /> }}
                </button>
                <button type="button" class="icon-button" aria-label=move || format!("Actions for {}", name()) title="Actions"
                    aria-expanded=move || is_out.get().to_string() on:click=move |_| toggle()
                >
                    <Icon glyph=Glyph::More />
                </button>
            </div>
            <Show when=move || mark.get() == Mark::Failed || port.get().is_some()>
                <div class="run-more">
                    <Show when=move || mark.get() == Mark::Failed>
                        <button type="button" class="button is-small" disabled=runs.busy
                            title="Puts a prompt with the output into the prompt box"
                            on:click=move |_| runs.fix(cockpit, FixRequest::Command { id })
                        >"Fix this"</button>
                    </Show>
                    {move || port.get().map(|port| view! {
                        <button type="button" class="button is-small" on:click=move |_| previews.show(cockpit)>
                            <Icon glyph=Glyph::Globe />
                            {format!("Open localhost:{port}")}
                        </button>
                    })}
                </div>
            </Show>
            <Show when=move || is_out.get()>
                <div class="tree-acts">
                    <Show when=move || has_output.get()>
                        <button type="button" on:click=open><Icon glyph=Glyph::Terminal />"Show the output"</button>
                    </Show>
                    <button type="button" on:click=edit><Icon glyph=Glyph::Pencil />"Edit"</button>
                    <button type="button" disabled=move || runs.busy.get() || at() == Some(0) on:click=move |_| runs.shift(cockpit, id, -1)>
                        <Icon glyph=Glyph::Send />"Move up"
                    </button>
                    <button type="button" disabled=move || runs.busy.get() || is_last() on:click=move |_| runs.shift(cockpit, id, 1)>
                        <Icon glyph=Glyph::ArrowDown />"Move down"
                    </button>
                    <button type="button" disabled=runs.busy on:click=move |_| runs.delete(cockpit, id)>
                        <Icon glyph=Glyph::Trash />
                        {move || if is_running() { "Stop and delete" } else { "Delete" }}
                    </button>
                </div>
            </Show>
        </li>
    }
}

/// Found in the files of the project. Adding or running one saves it.
#[component]
pub fn Suggestions() -> impl IntoView {
    let cockpit = use_cockpit();
    let runs = cockpit.runs;
    let list = Memo::new(move |_| runs.read(|page| page.suggestions.clone()));
    let row = move |found: Suggestion| {
        let command = StoredValue::new(RunCommand {
            id: 0,
            name: found.name.clone(),
            command: found.command.clone(),
            folder: found.folder.clone(),
        });
        let from = match found.about.as_str() {
            "" => format!("From {}", found.source),
            about => format!("From {}: {about}", found.source),
        };
        view! {
            <li class="run-item is-new">
                <div class="run-row">
                    <div class="run-open">
                        <strong>{found.name.clone()}</strong>
                        <code>{place(&found.command, &found.folder)}</code>
                        <span class="run-state">{from}</span>
                    </div>
                    <button type="button" class="icon-button run-go" disabled=runs.busy
                        aria-label=format!("Add and run {}", found.command) title="Add and run"
                        on:click=move |_| runs.add(cockpit, command.get_value(), true)
                    ><Icon glyph=Glyph::Play /></button>
                    <button type="button" class="icon-button" disabled=runs.busy
                        aria-label=format!("Add {}", found.command) title="Add"
                        on:click=move |_| runs.add(cockpit, command.get_value(), false)
                    ><Icon glyph=Glyph::Plus /></button>
                </div>
            </li>
        }
    };
    view! { <ul class="run-list">{move || list.get().into_iter().map(row).collect_view()}</ul> }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_tap_goes_from_one_to_another() {
        assert_eq!(toggled(None, 1), Some(1));
        assert_eq!(toggled(Some(2), 1), Some(1));
        assert_eq!(toggled(Some(1), 1), None);
    }

    #[test]
    fn states_in_words() {
        let last = |ended_ms, exit, stopped| RunResult {
            started_ms: 10_000,
            ended_ms,
            exit,
            stopped,
            ..Default::default()
        };
        let words = |last: RunResult| describe(Some(&last), 200_000);
        assert_eq!(describe(None, 0), "Not run yet");
        assert_eq!(words(last(None, None, false)), "Running, 3m 10s");
        assert_eq!(
            words(last(Some(12_000), Some(0), false)),
            "Passed in 2.0s, 3m ago"
        );
        assert_eq!(
            words(last(Some(12_000), Some(101), false)),
            "Failed with exit code 101, 3m ago"
        );
        assert_eq!(words(last(Some(199_000), None, true)), "Stopped just now");
    }
}
