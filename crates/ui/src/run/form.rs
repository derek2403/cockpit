//! The dialog that adds or changes a command.

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use protocol::{MAX_COMMAND_NAME, RunCommand};

use crate::icons::{Glyph, Icon};
use crate::state::use_cockpit;

#[component]
pub fn CommandForm() -> impl IntoView {
    let runs = use_cockpit().runs;
    let dialog = NodeRef::<html::Dialog>::new();
    Effect::new(move || {
        let Some(dialog) = dialog.get() else { return };
        let is_wanted = runs.form.with(Option::is_some);
        if is_wanted && !dialog.open() {
            crate::dom::show_modal(&dialog);
        } else if !is_wanted && dialog.open() {
            dialog.close();
        }
    });
    let is_new = move || {
        runs.form
            .with(|form| form.as_ref().is_none_or(|c| c.id == 0))
    };
    // The browser closes the dialog, and nothing behind it.
    let on_keydown = |event: ev::KeyboardEvent| {
        if event.key() == "Escape" {
            event.stop_propagation();
        }
    };
    view! {
        <dialog class="dialog run-dialog" node_ref=dialog aria-labelledby="run-form-title"
            on:close=move |_| runs.form.set(None) on:keydown=on_keydown
        >
            <div class="dialog-head">
                <h2 id="run-form-title">{move || if is_new() { "Add a command" } else { "Edit command" }}</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| runs.form.set(None)>
                    <Icon glyph=Glyph::Close />
                </button>
            </div>
            {move || runs.form.get().map(|command| view! { <Fields command=command /> })}
        </dialog>
    }
}

#[component]
fn Fields(command: RunCommand) -> impl IntoView {
    let cockpit = use_cockpit();
    let runs = cockpit.runs;
    let name = RwSignal::new(command.name.clone());
    let script = RwSignal::new(command.command.clone());
    let folder = RwSignal::new(command.folder.clone());
    let id = command.id;
    let first = NodeRef::<html::Input>::new();
    Effect::new(move || {
        if let Some(first) = first.get() {
            let _ = first.focus();
        }
    });
    let is_ready = move || !runs.busy.get() && script.with(|script| !script.trim().is_empty());
    let save = move |event: ev::SubmitEvent| {
        event.prevent_default();
        if !untrack(is_ready) {
            return;
        }
        let wanted = RunCommand {
            id,
            name: name.get_untracked(),
            command: script.get_untracked(),
            folder: folder.get_untracked(),
        };
        runs.change(
            cockpit,
            |all| match all.iter_mut().find(|other| id != 0 && other.id == id) {
                Some(known) => *known = wanted,
                None => all.push(RunCommand { id: 0, ..wanted }),
            },
            // What was typed stays there if the Mac refuses it.
            move |_| runs.form.set(None),
        );
    };
    view! {
        <form class="job-form" on:submit=save>
            {move || runs.error.get().map(|error| view! {
                <div class="error-box" role="alert"><Icon glyph=Glyph::Alert /><span>{error}</span></div>
            })}
            <label>
                <span>"Command"</span>
                <input type="text" class="job-cron" node_ref=first placeholder="npm test" autocomplete="off" autocapitalize="off" spellcheck="false"
                    prop:value=script on:input=move |event| script.set(event_target_value(&event)) />
            </label>
            <label>
                <span>"Name (optional)"</span>
                <input type="text" placeholder="Tests" autocomplete="off" maxlength=MAX_COMMAND_NAME
                    prop:value=name on:input=move |event| name.set(event_target_value(&event)) />
            </label>
            <label>
                <span>"Folder in the project (optional)"</span>
                <input type="text" class="job-cron" placeholder="apps/web" autocomplete="off" autocapitalize="off" spellcheck="false"
                    prop:value=folder on:input=move |event| folder.set(event_target_value(&event)) />
            </label>
            <p class="job-note">{format!("Runs in your login shell on {}, as if you typed it into a terminal.", crate::host::current().name)}</p>
            <div class="job-foot">
                <button type="button" class="button" on:click=move |_| runs.form.set(None)>"Cancel"</button>
                <button type="submit" class="button is-primary" disabled=move || !is_ready()>"Save"</button>
            </div>
        </form>
    }
}
